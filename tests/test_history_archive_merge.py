import sqlite3
from contextlib import closing
from pathlib import Path

import pytest

from hebbian_rua.history_archive import (
    HistoryArchiveError,
    export_history,
    merge_history,
)


def _history_archive(
    directory: Path,
    *,
    run_id: str,
    robot_id: str | None,
    session_id: str | None,
    agent_event: bool = False,
    agent_robot_id: str | None = None,
    agent_session_id: str | None = None,
) -> Path:
    directory.mkdir()
    with closing(sqlite3.connect(directory / "history.sqlite3")) as history:
        history.executescript(
            """
            CREATE TABLE job_submissions (
                run_id TEXT PRIMARY KEY,
                server_instance_id TEXT NOT NULL,
                submitted_unix_nano TEXT NOT NULL,
                robot_id TEXT,
                session_id TEXT
            );
            CREATE TABLE job_events (
                sequence INTEGER PRIMARY KEY,
                run_id TEXT NOT NULL,
                received_unix_nano TEXT NOT NULL,
                kind TEXT NOT NULL,
                payload TEXT NOT NULL
            );
            CREATE TABLE agent_events (
                sequence INTEGER PRIMARY KEY,
                event_id TEXT NOT NULL UNIQUE,
                task_id TEXT NOT NULL,
                received_unix_nano TEXT NOT NULL,
                payload TEXT NOT NULL,
                robot_id TEXT,
                session_id TEXT
            );
            """
        )
        history.execute(
            "INSERT INTO job_submissions VALUES (?, 'server', '100', ?, ?)",
            (run_id, robot_id, session_id),
        )
        history.execute(
            "INSERT INTO job_events VALUES (1, ?, '100', 'submitted', '{}')",
            (run_id,),
        )
        if agent_event:
            history.execute(
                "INSERT INTO agent_events "
                "(event_id, task_id, received_unix_nano, payload, robot_id, session_id) "
                "VALUES (?, 'task', '100', '{}', ?, ?)",
                (
                    f"event-{run_id}",
                    robot_id if agent_robot_id is None else agent_robot_id,
                    session_id if agent_session_id is None else agent_session_id,
                ),
            )
        history.commit()
    return directory


@pytest.mark.parametrize(
    ("robot_id", "session_id", "conflicts"),
    [
        ("robot-a", "session-a", False),
        ("robot-b", "session-a", True),
        ("robot-a", "session-b", True),
    ],
)
def test_history_merge_checks_robot_and_session_identity(
    tmp_path: Path, robot_id: str, session_id: str, conflicts: bool
) -> None:
    first = _history_archive(
        tmp_path / "first", run_id="run", robot_id="robot-a", session_id="session-a"
    )
    second = _history_archive(
        tmp_path / "second", run_id="run", robot_id=robot_id, session_id=session_id
    )

    if conflicts:
        with pytest.raises(HistoryArchiveError, match="Conflicting job run ID run"):
            merge_history([first, second], tmp_path / "merged")
    else:
        merge_history([first, second], tmp_path / "merged")


def test_history_merge_preserves_robot_and_session_identity(tmp_path: Path) -> None:
    first = _history_archive(
        tmp_path / "first",
        run_id="run-a",
        robot_id="robot-a",
        session_id="session-a",
    )
    second = _history_archive(
        tmp_path / "second",
        run_id="run-b",
        robot_id="robot-b",
        session_id="session-b",
        agent_event=True,
    )
    merged = tmp_path / "merged"

    merge_history([first, second], merged)

    with closing(sqlite3.connect(merged / "history.sqlite3")) as history:
        submission_identity = history.execute(
            "SELECT robot_id, session_id FROM job_submissions WHERE run_id = 'run-b'"
        ).fetchone()
        event_identity = history.execute(
            "SELECT robot_id, session_id FROM agent_events WHERE event_id = 'event-run-b'"
        ).fetchone()
    assert submission_identity == ("robot-b", "session-b")
    assert event_identity == ("robot-b", "session-b")


@pytest.mark.parametrize(
    ("second_robot_id", "second_session_id", "conflicts"),
    [
        ("robot-a", "session-a", False),
        ("robot-b", "session-a", True),
        ("robot-a", "session-b", True),
    ],
)
def test_history_merge_checks_duplicate_agent_event_identity(
    tmp_path: Path,
    second_robot_id: str,
    second_session_id: str,
    conflicts: bool,
) -> None:
    first = _history_archive(
        tmp_path / "first",
        run_id="shared-run",
        robot_id="job-robot",
        session_id="job-session",
        agent_event=True,
        agent_robot_id="robot-a",
        agent_session_id="session-a",
    )
    second = _history_archive(
        tmp_path / "second",
        run_id="shared-run",
        robot_id="job-robot",
        session_id="job-session",
        agent_event=True,
        agent_robot_id=second_robot_id,
        agent_session_id=second_session_id,
    )
    merged = tmp_path / "merged"

    if conflicts:
        with pytest.raises(HistoryArchiveError, match="Conflicting agent event ID"):
            merge_history([first, second], merged)
    else:
        merge_history([first, second], merged)

        with closing(sqlite3.connect(merged / "history.sqlite3")) as history:
            events = history.execute(
                "SELECT event_id, task_id, payload, robot_id, session_id "
                "FROM agent_events WHERE event_id = 'event-shared-run'"
            ).fetchall()
        assert events == [("event-shared-run", "task", "{}", "robot-a", "session-a")]


@pytest.mark.parametrize("missing_kind", ["job", "event"])
def test_incomplete_trace_sources_cannot_silently_break_links(
    tmp_path: Path, missing_kind: str
) -> None:
    original = _history_archive(
        tmp_path / "original",
        run_id="anonymous",
        robot_id=None,
        session_id=None,
        agent_event=True,
    )
    archive = tmp_path / "archive"
    export_history(original, archive)
    # WHY: Older mergers copied the first input's source table but added rows
    # from later inputs without their source memberships.
    with closing(sqlite3.connect(archive / "history.sqlite3")) as history, history:
        history.execute(
            "DELETE FROM history_archive_trace_sources WHERE kind = ?", (missing_kind,)
        )

    destination = tmp_path / "combined"
    with pytest.raises(HistoryArchiveError, match="original exports"):
        export_history(archive, destination)
    with pytest.raises(HistoryArchiveError, match="original exports"):
        merge_history([original, archive], destination)
    merge_history([original, original], destination)
