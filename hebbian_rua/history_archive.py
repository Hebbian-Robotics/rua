import hashlib
import json
import shutil
import sqlite3
from argparse import ArgumentParser
from collections import defaultdict
from collections.abc import Generator, Sequence
from contextlib import closing, contextmanager
from itertools import pairwise
from pathlib import Path
from typing import NamedTuple, TextIO
from uuid import uuid4

DATABASE_NAME = "history.sqlite3"
MCAP_MAGIC = b"\x89MCAP0\r\n"

ARCHIVE_SCHEMA = """
CREATE TABLE IF NOT EXISTS history_archive_artifacts (
    name TEXT PRIMARY KEY NOT NULL,
    relative_path TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    size_bytes INTEGER NOT NULL
) STRICT;
DROP VIEW IF EXISTS history_archive_recordings;
CREATE VIEW history_archive_recordings AS
SELECT events.run_id, events.payload ->> '$.name' AS name,
       events.payload ->> '$.captured_unix_nano' AS captured_unix_nano,
       artifacts.relative_path, artifacts.sha256, artifacts.size_bytes
FROM job_events events
LEFT JOIN history_archive_artifacts artifacts
    ON artifacts.name = events.payload ->> '$.name'
WHERE events.kind = 'recording';
DROP VIEW IF EXISTS history_archive_job_trace;
CREATE VIEW history_archive_job_trace AS
WITH trace_events AS NOT MATERIALIZED (
    SELECT jobs.run_id, events.*
    FROM job_submissions jobs
    JOIN agent_events events ON events.robot_id IS jobs.robot_id
    WHERE jobs.robot_id IS NOT NULL OR EXISTS (
        SELECT 1 FROM history_archive_trace_sources job
        JOIN history_archive_trace_sources event USING (source)
        WHERE job.kind = 'job' AND job.id = jobs.run_id
          AND event.kind = 'event' AND event.id = events.event_id
    )
), submissions AS (
    SELECT events.run_id,
           events.payload ->> '$.operator.holder' AS operator,
           events.payload ->> '$.trace_context.task_id' AS task_id,
           events.payload ->> '$.trace_context.turn_id' AS turn_id,
           events.payload ->> '$.trace_context.tool_call_id' AS tool_call_id
    FROM job_events events
    WHERE events.kind = 'submitted'
), links AS (
    SELECT submissions.*,
           (SELECT event_id FROM trace_events turn WHERE turn.task_id = submissions.task_id
              AND turn.run_id = jobs.run_id
              AND turn.payload ->> '$.event.kind' = 'model_turn'
              AND turn.payload ->> '$.event.turn_id' = submissions.turn_id
            ORDER BY sequence DESC LIMIT 1) AS model_event_id,
           (SELECT event_id FROM trace_events result WHERE result.task_id = submissions.task_id
              AND result.run_id = jobs.run_id
              AND result.payload ->> '$.event.kind' = 'tool_result'
              AND result.payload ->> '$.event.turn_id' = submissions.turn_id
              AND result.payload ->> '$.event.tool_call_id' = submissions.tool_call_id
            ORDER BY sequence DESC LIMIT 1) AS tool_result_event_id,
           (SELECT event_id FROM trace_events call WHERE call.task_id = submissions.task_id
              AND call.run_id = jobs.run_id
              AND call.payload ->> '$.event.kind' = 'app_tool_call'
              AND call.payload ->> '$.event.tool_call_id' = submissions.tool_call_id
            ORDER BY sequence DESC LIMIT 1) AS app_tool_call_event_id,
           (SELECT event_id FROM trace_events outcome WHERE outcome.task_id = submissions.task_id
              AND outcome.run_id = jobs.run_id
              AND outcome.payload ->> '$.event.kind' = 'task_finished'
            ORDER BY sequence DESC LIMIT 1) AS task_outcome_event_id
    FROM submissions
    JOIN job_submissions jobs ON jobs.run_id = submissions.run_id
)
SELECT links.*,
       CASE
           WHEN operator = 'manual' AND task_id IS NULL THEN 'manual'
           WHEN task_id IS NULL THEN 'robot_only'
           WHEN app_tool_call_event_id IS NOT NULL THEN 'linked'
           WHEN model_event_id IS NULL OR tool_result_event_id IS NULL
                OR task_outcome_event_id IS NULL THEN 'partial'
           ELSE 'linked'
       END AS capture
FROM links;
"""


class HistoryArchiveError(ValueError):
    pass


@contextmanager
def _new_archive(destination: Path) -> Generator[None]:
    destination.mkdir()
    try:
        yield
    except BaseException:
        shutil.rmtree(destination)
        raise


def _read_history(directory: Path) -> sqlite3.Connection:
    database = directory / DATABASE_NAME
    if not database.is_file() or database.is_symlink():
        raise HistoryArchiveError(f"History database unavailable at {database}")
    return sqlite3.connect(f"{database.resolve().as_uri()}?mode=ro", uri=True)


_ANONYMOUS_TRACE_ROWS = """
    SELECT 'job' AS kind, run_id AS id FROM job_submissions WHERE robot_id IS NULL
    UNION ALL
    SELECT 'event', event_id FROM agent_events WHERE robot_id IS NULL
"""


def _merge_trace_sources(
    target: sqlite3.Connection, source: sqlite3.Connection
) -> None:
    # WHY: Neither a robot nor a session is required at recording time. Only
    # submissions have a server instance, so keep anonymous rows together by input.
    if source.execute(
        "SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'history_archive_trace_sources'"
    ).fetchone():
        # WHY: Older mergers retain only the first archive's memberships. Check
        # each input before another archive's matching IDs can hide a gap.
        if source.execute(
            f"""
            SELECT 1 FROM ({_ANONYMOUS_TRACE_ROWS}) AS anonymous
            WHERE NOT EXISTS (
                SELECT 1 FROM history_archive_trace_sources AS membership
                WHERE membership.kind = anonymous.kind AND membership.id = anonymous.id
            ) LIMIT 1
            """
        ).fetchone():
            raise HistoryArchiveError(
                "Incomplete history trace sources. Merge the original exports again."
            )
        if source is not target:
            target.executemany(
                "INSERT INTO history_archive_trace_sources VALUES (?, ?, ?) ON CONFLICT DO NOTHING",
                source.execute(
                    "SELECT kind, id, source FROM history_archive_trace_sources"
                ),
            )
        return

    # CONSTRAINT: Older archives have no record of their original merge boundaries.
    # A job or event can occur in several overlapping snapshots.
    target.execute(
        """
        CREATE TABLE IF NOT EXISTS history_archive_trace_sources (
            kind TEXT NOT NULL, id TEXT NOT NULL, source TEXT NOT NULL,
            PRIMARY KEY (kind, id, source)
        ) STRICT, WITHOUT ROWID
        """
    )
    target.executemany(
        "INSERT INTO history_archive_trace_sources VALUES (?, ?, ?)",
        source.execute(
            f"SELECT kind, id, ? FROM ({_ANONYMOUS_TRACE_ROWS})", (uuid4().hex,)
        ),
    )


def _snapshot(source: Path, destination: Path) -> None:
    with (
        closing(_read_history(source)) as history,
        closing(sqlite3.connect(destination / DATABASE_NAME)) as snapshot,
    ):
        history.backup(snapshot)
        snapshot.execute("PRAGMA journal_mode = DELETE")
        with snapshot:
            _merge_trace_sources(snapshot, snapshot)


def _finalized_recording(directory: Path, name: str) -> Path | None:
    if not name or name.startswith(".") or Path(name).name != name or "\\" in name:
        raise HistoryArchiveError(f"Invalid recording name {name!r}")
    recording_directory = directory / name
    recording = recording_directory / "recording.mcap"
    if (
        recording_directory.is_symlink()
        or recording.is_symlink()
        or not recording.is_file()
    ):
        return None
    with recording.open("rb") as archive:
        if archive.read(len(MCAP_MAGIC)) != MCAP_MAGIC:
            return None
        if archive.seek(-len(MCAP_MAGIC), 2) < len(MCAP_MAGIC):
            return None
        return recording if archive.read() == MCAP_MAGIC else None


def _sha256(path: Path) -> str:
    with path.open("rb") as data:
        return hashlib.file_digest(data, "sha256").hexdigest()


def _has_sessions(history: sqlite3.Connection) -> bool:
    # CONSTRAINT: Archives from servers without sessions have no table for them.
    table = history.execute(
        "SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'sessions'"
    ).fetchone()
    return table is not None


def _copy_recordings(
    history: sqlite3.Connection, sources: Sequence[Path], destination: Path
) -> None:
    history.executescript(ARCHIVE_SCHEMA)
    # INVARIANT: Index only files materialized in this archive.
    with history:
        history.execute("DELETE FROM history_archive_artifacts")
        references = """
            SELECT DISTINCT payload ->> '$.name' FROM job_events WHERE kind = 'recording'
        """
        if _has_sessions(history):
            # WHY: A recorded session can end without ever submitting a job.
            references += """
                UNION
                SELECT session ->> '$.recording' FROM sessions
                WHERE session ->> '$.recording' IS NOT NULL
            """
        for (name,) in history.execute(references):
            if not isinstance(name, str):
                raise HistoryArchiveError("Recording reference is missing its name")
            _copy_recording(history, sources, destination, name)


def _copy_recording(
    history: sqlite3.Connection,
    sources: Sequence[Path],
    destination: Path,
    name: str,
) -> None:
    target = destination / name / "recording.mcap"
    digest: str | None = None
    for source in sources:
        recording = _finalized_recording(source, name)
        if recording is None:
            continue
        if digest is None:
            target.parent.mkdir()
            shutil.copyfile(recording, target)
            digest = _sha256(target)
        elif digest != _sha256(recording):
            raise HistoryArchiveError(f"Conflicting recording contents for {name}")
    if digest is not None:
        history.execute(
            "INSERT INTO history_archive_artifacts VALUES (?, ?, ?, ?)",
            (
                name,
                target.relative_to(destination).as_posix(),
                digest,
                target.stat().st_size,
            ),
        )


def _merge_agent_events(target: sqlite3.Connection, source: sqlite3.Connection) -> None:
    for event_id, task_id, received, payload, robot_id, session_id in source.execute(
        "SELECT event_id, task_id, received_unix_nano, payload, robot_id, session_id "
        "FROM agent_events ORDER BY sequence"
    ):
        existing = target.execute(
            "SELECT task_id, payload, robot_id, session_id "
            "FROM agent_events WHERE event_id = ?",
            (event_id,),
        ).fetchone()
        if existing is None:
            target.execute(
                "INSERT INTO agent_events "
                "(event_id, task_id, received_unix_nano, payload, robot_id, session_id) "
                "VALUES (?, ?, ?, ?, ?, ?)",
                (event_id, task_id, received, payload, robot_id, session_id),
            )
        elif existing != (task_id, payload, robot_id, session_id):
            raise HistoryArchiveError(f"Conflicting agent event ID {event_id}")


def _merge_job_events(
    target: sqlite3.Connection, source: sqlite3.Connection, run_id: str
) -> None:
    # CONSTRAINT: The per-run prefix survives repeated exports. Database row IDs are local.
    event_query = (
        "SELECT received_unix_nano, kind, payload FROM job_events "
        "WHERE run_id = ? ORDER BY sequence"
    )
    existing = iter(target.execute(event_query, (run_id,)))
    for event in source.execute(event_query, (run_id,)):
        stored = next(existing, None)
        if stored is None:
            target.execute(
                "INSERT INTO job_events (run_id, received_unix_nano, kind, payload) "
                "VALUES (?, ?, ?, ?)",
                (run_id, *event),
            )
        elif stored != event:
            raise HistoryArchiveError(f"Conflicting event history for job run {run_id}")


def _merge_job_runs(target: sqlite3.Connection, source: sqlite3.Connection) -> None:
    for run_id, instance_id, submitted, robot_id, session_id in source.execute(
        "SELECT run_id, server_instance_id, submitted_unix_nano, robot_id, session_id "
        "FROM job_submissions"
    ):
        existing = target.execute(
            "SELECT server_instance_id, submitted_unix_nano, robot_id, session_id "
            "FROM job_submissions "
            "WHERE run_id = ?",
            (run_id,),
        ).fetchone()
        if existing is None:
            target.execute(
                "INSERT INTO job_submissions "
                "(run_id, server_instance_id, submitted_unix_nano, robot_id, session_id) "
                "VALUES (?, ?, ?, ?, ?)",
                (run_id, instance_id, submitted, robot_id, session_id),
            )
        elif existing != (instance_id, submitted, robot_id, session_id):
            raise HistoryArchiveError(f"Conflicting job run ID {run_id}")
        _merge_job_events(target, source, run_id)


class _SessionRow(NamedTuple):
    session_id: str
    started_unix_nano: int
    confirmed_unix_nano: int
    ended_unix_nano: int | None
    session: str
    accounts: str

    def identity(self) -> tuple[object, ...]:
        # INVARIANT: Only these two fields change after a session starts.
        fixed = {
            name: value
            for name, value in json.loads(self.session).items()
            if name not in {"clients", "phase"} and value is not None
        }
        return self.started_unix_nano, fixed

    def outcome(self) -> tuple[object, ...] | None:
        if self.ended_unix_nano is None:
            return None
        return self.ended_unix_nano, json.loads(self.session)["phase"]["reason"]


_SESSION_COLUMNS = ", ".join(_SessionRow._fields)

# WHY: The schema text inside an archive is untrusted, so it is never executed.
_SESSIONS_SCHEMA = (
    """
    CREATE TABLE IF NOT EXISTS sessions (
        session_id TEXT PRIMARY KEY NOT NULL,
        started_unix_nano INTEGER NOT NULL,
        confirmed_unix_nano INTEGER NOT NULL,
        ended_unix_nano INTEGER,
        session TEXT NOT NULL CHECK (json_valid(session)),
        accounts TEXT NOT NULL CHECK (json_valid(accounts))
    ) STRICT
    """,
    "CREATE INDEX IF NOT EXISTS sessions_by_start ON sessions(started_unix_nano)",
)


def _latest_session(snapshots: set[_SessionRow]) -> _SessionRow:
    # WHY: Crash recovery ends a session without advancing its confirmation time.
    ordered = sorted(
        snapshots,
        key=lambda row: (row.confirmed_unix_nano, row.ended_unix_nano is not None),
    )
    for earlier, later in pairwise(ordered):
        if earlier.identity() != later.identity():
            raise HistoryArchiveError(f"Conflicting session ID {later.session_id}")
        if earlier.outcome() not in {None, later.outcome()} or (
            earlier.confirmed_unix_nano == later.confirmed_unix_nano
            and earlier.outcome() == later.outcome()
        ):
            raise HistoryArchiveError(
                f"Conflicting snapshots of session {later.session_id}"
            )
    return ordered[-1]


def _collect_sessions(
    target: sqlite3.Connection,
    source: sqlite3.Connection,
    snapshots: defaultdict[str, set[_SessionRow]],
) -> None:
    if not _has_sessions(source):
        return
    for statement in _SESSIONS_SCHEMA:
        target.execute(statement)
    for values in source.execute(f"SELECT {_SESSION_COLUMNS} FROM sessions"):
        row = _SessionRow(*values)
        snapshots[row.session_id].add(row)


# WHY: Accepts the robot's directory itself, or a server's recordings directory when the
# server runs exactly one robot.
def robot_recordings(recordings: Path) -> Path:
    if (recordings / DATABASE_NAME).is_file():
        return recordings
    robots_root = recordings / "api-groups" / "recordings"
    robots = sorted(path for path in robots_root.glob("*") if path.is_dir())
    match robots:
        case [robot]:
            return robot
        case []:
            raise HistoryArchiveError(f"History database unavailable at {recordings}")
        case _:
            names = ", ".join(str(robot) for robot in robots)
            raise HistoryArchiveError(
                f"{recordings} holds several robots' history. Export one of: {names}"
            )


def export_history(source: Path, destination: Path) -> None:
    source = robot_recordings(source)
    with _new_archive(destination):
        _snapshot(source, destination)
        with closing(sqlite3.connect(destination / DATABASE_NAME)) as history:
            _copy_recordings(history, (source,), destination)


def merge_history(sources: Sequence[Path], destination: Path) -> None:
    if len(sources) < 2:
        raise HistoryArchiveError("Provide at least two history archives")
    with _new_archive(destination):
        _snapshot(sources[0], destination)
        with closing(sqlite3.connect(destination / DATABASE_NAME)) as target:
            target.execute("PRAGMA foreign_keys = ON")
            # WHY: A later snapshot can hide a conflict between two others, so none is
            # dropped before every archive has been read.
            sessions: defaultdict[str, set[_SessionRow]] = defaultdict(set)
            with target:
                _collect_sessions(target, target, sessions)
                for directory in sources[1:]:
                    with closing(_read_history(directory)) as source:
                        source.execute("BEGIN")
                        _collect_sessions(target, source, sessions)
                        _merge_agent_events(target, source)
                        _merge_job_runs(target, source)
                        _merge_trace_sources(target, source)
                for snapshots in sessions.values():
                    target.execute(
                        f"INSERT OR REPLACE INTO sessions ({_SESSION_COLUMNS}) VALUES (?, ?, ?, ?, ?, ?)",
                        _latest_session(snapshots),
                    )
            _copy_recordings(target, sources, destination)


def query_history(directory: Path, statement: str, output: TextIO) -> None:
    with closing(_read_history(directory)) as history:
        history.execute("PRAGMA query_only = ON")
        cursor = history.execute(statement)
        columns = [description[0] for description in cursor.description or ()]
        if len(set(columns)) != len(columns):
            raise HistoryArchiveError(
                "Query returned duplicate column names; use distinct SQL aliases"
            )
        for row in cursor:
            record = dict(zip(columns, row, strict=True))
            try:
                line = json.dumps(record, allow_nan=False)
            except ValueError as error:
                raise HistoryArchiveError(
                    "Query returned a non-finite number that JSON cannot represent"
                ) from error
            except TypeError as error:
                raise HistoryArchiveError(
                    "Query returned a BLOB. Use hex() in the query to return text."
                ) from error
            print(line, file=output)


def history_command(arguments: list[str], output: TextIO) -> None:
    parser = ArgumentParser(
        prog="rua debug history",
        description="Portable, offline copies of server-owned history and its finalized recordings.",
    )
    commands = parser.add_subparsers(dest="action", required=True)
    export = commands.add_parser(
        "export", help="Export history from a recordings directory"
    )
    export.add_argument("recordings", type=Path)
    export.add_argument("destination", type=Path)
    merge = commands.add_parser("merge", help="Merge two or more exported archives")
    merge.add_argument("destination", type=Path)
    merge.add_argument("archives", type=Path, nargs="+")
    query = commands.add_parser(
        "query", help="Run a read-only SQL query against an archive"
    )
    query.add_argument("archive", type=Path)
    query.add_argument("sql")
    options = parser.parse_args(arguments)
    try:
        match options.action:
            case "export":
                export_history(options.recordings, options.destination)
            case "merge":
                merge_history(options.archives, options.destination)
            case "query":
                query_history(options.archive, options.sql, output)
    except (HistoryArchiveError, OSError, sqlite3.Error) as error:
        parser.exit(1, f"{parser.prog}: {error}\n")
