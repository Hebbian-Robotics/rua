import json
import re
import shutil
import sqlite3
import tomllib
from collections import Counter
from collections.abc import Generator, Iterator
from contextlib import closing, contextmanager
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Any, Literal

type JsonObject = dict[str, Any]
type InputKind = Literal["configuration", "profile", "job", "history"]

SQLITE_SIDECARS = ("-wal", "-shm", "-journal")


@contextmanager
def _input_context(location: str) -> Generator[None, None, None]:
    try:
        yield
    except (ValueError, KeyError, TypeError, AttributeError, sqlite3.Error) as error:
        raise ValueError(f"{location}: {error}") from error


def _reject_duplicate_json_keys(pairs: list[tuple[str, Any]]) -> JsonObject:
    document = dict(pairs)
    if len(document) != len(pairs):
        raise ValueError("Duplicate JSON field")
    return document


def _parse_json_object(text: str) -> JsonObject:
    document = json.loads(text, object_pairs_hook=_reject_duplicate_json_keys)
    if not isinstance(document, dict):
        raise ValueError("Expected a JSON object")
    return document


def _rename_field(document: JsonObject, previous: str, current: str) -> None:
    if not isinstance(document, dict):
        raise ValueError(f"Expected an object containing {previous} or {current}")
    if previous in document:
        if current in document:
            raise ValueError(f"Found both {previous} and {current}")
        document[current] = document.pop(previous)
    elif current not in document:
        raise ValueError(f"Missing {previous} or {current}")


def _migrate_profile_toml(text: str) -> str:
    # WHY: Keep comments, including measured mounting instructions. Verify the
    # parsed result so a nested key or text inside a string can never be renamed.
    expected = tomllib.loads(text)
    if "arms" in expected:
        _rename_field(expected, "arms", "control_groups")
        text = re.sub(
            r"""(?m)^([ \t]*["']?)arms(?=["']?[ \t]*=)""",
            r"\1control_groups",
            text,
            count=1,
        )
    if expected.get("urdf_naming") == "arm_prefixed":
        expected["urdf_naming"] = "group_prefixed"
        text = re.sub(
            r"""(?m)^([ \t]*["']?urdf_naming["']?[ \t]*=[ \t]*["']+)arm_prefixed""",
            r"\1group_prefixed",
            text,
            count=1,
        )
    if tomllib.loads(text) != expected:
        raise ValueError(
            "Cannot safely rewrite this TOML layout. Review the profile manually."
        )
    return text


def _migrate_group_settings(settings: JsonObject) -> None:
    # INVARIANT: Physical Composition.host is an object. Its arms and the arm
    # in a wrist placement participate in robot identity and must stay intact.
    if not isinstance(settings.get("host"), str | None) or "controllers" in settings:
        raise ValueError("Expected controller provisioning or group settings")
    if "parked" in settings:
        raise ValueError("Resolve parked controllers before migrating their selectors")
    _rename_field(settings, "arms", "control_groups")
    if not isinstance(settings["control_groups"], dict):
        raise ValueError("Expected control group bindings keyed by name")


def _migrate_configuration(document: JsonObject) -> None:
    if "configuration" in document:
        _migrate_group_settings(document["configuration"])
        for key in ("verified_configuration", "provisioning"):
            if document.get(key) is not None:
                _migrate_group_settings(document[key])
        return
    settings = document["provisioning"] if "controller" in document else document
    _migrate_group_settings(settings)
    if "deployment" in settings:
        for binding in settings["control_groups"].values():
            if binding["source"] == "profile":
                _rename_field(binding, "profile_arm", "profile_control_group")


def _migrate_job_steps(steps: list[JsonObject]) -> None:
    if not isinstance(steps, list):
        raise ValueError("Expected a list of job steps")
    for step in steps:
        _rename_field(step, "arms", "control_groups")
        if not isinstance(step["control_groups"], dict):
            raise ValueError("Expected a job step keyed by control group name")


def _migrate_job_program(program: JsonObject) -> None:
    match program["kind"]:
        case "interactive":
            _rename_field(program, "arm", "control_group")
        case "source":
            _migrate_job_steps(program["job"]["steps"])
        case "continue":
            _migrate_job_steps(program["remaining"]["steps"])
        case "compiled":
            # WHY: This is only the original ID in the submission record.
            return
        case _:
            raise ValueError("Unknown job program")


def _migrate_job_run(run: JsonObject) -> None:
    _rename_field(run, "arms", "control_groups")
    _migrate_job_steps(run["requested_steps"])
    for step in run["steps"]:
        for entry in step:
            _rename_field(entry, "arm", "control_group")
            command = entry["record"]["command"]
            if command["kind"] == "move" and "group_id" in command:
                _rename_field(command, "group_id", "synchronized_move_id")
    if run["phase"]["state"] == "stopped":
        failure = run["phase"]["failure"]
        if failure["stage"] == "preparation":
            _rename_field(failure, "arm", "control_group")
        if failure.get("reason") == "arm_busy":
            failure["reason"] = "control_group_busy"


def _is_obsolete_compilation(artifact: JsonObject) -> bool:
    version = artifact.get("schema_version")
    if type(version) is not int or not 1 <= version <= 8:
        raise ValueError("Unsupported compilation schema")
    return version < 8


def _migrate_saved_job(document: JsonObject, counts: Counter[str]) -> JsonObject:
    if "artifact" in document or "schema_version" in document or "compiled" in document:
        artifact = document.get("artifact", document)
        if not _is_obsolete_compilation(artifact):
            return document
        # ROBOT-SAFETY: Only the compiler can produce a valid plan and digest
        # for the new schema and live targets. Never upgrade an artifact.
        if "execution" in artifact:
            document = artifact["execution"]
            counts["run records extracted"] += 1
        else:
            source = artifact.get("source")
            if not isinstance(source, dict) or source.keys() != {"steps"}:
                raise ValueError(
                    "This artifact does not contain a standalone job source"
                )
            _migrate_job_steps(source["steps"])
            counts["source jobs extracted"] += 1
            return source
    if "submission" in document:
        _migrate_job_program(document["submission"]["request"])
        if document.get("run") is not None:
            _migrate_job_run(document["run"])
        compilation = document.get("compilation")
        if compilation is not None and _is_obsolete_compilation(compilation):
            document["compilation"] = None
            counts["compilations invalidated"] += 1
    elif "requested_steps" in document:
        _migrate_job_run(document)
    elif "program" in document:
        _migrate_job_program(document["program"])
    elif "request_fingerprint" in document:
        _migrate_job_program(document["request"])
    elif "steps" in document:
        _migrate_job_steps(document["steps"])
    else:
        _migrate_job_program(document)
    return document


def _history_rows(
    connection: sqlite3.Connection, query: str
) -> Iterator[tuple[Any, ...]]:
    # WHY: Finish each SELECT before updating that table. A long history can
    # contain thousands of checkpoints, each with a complete program.
    last_row = -1
    while batch := connection.execute(query, (last_row,)).fetchall():
        yield from batch
        last_row = batch[-1][0]


def _migrate_job_events(connection: sqlite3.Connection, counts: Counter[str]) -> None:
    for sequence, kind, payload in _history_rows(
        connection,
        """SELECT sequence, kind, payload FROM job_events
           WHERE sequence > ? AND kind IN ('submitted', 'run_state', 'compiled')
           ORDER BY sequence LIMIT 32""",
    ):
        with _input_context(f"job_events sequence {sequence}"):
            event = _parse_json_object(payload)
            if kind == "compiled":
                if _is_obsolete_compilation(event):
                    # WHY: The trace reader selects 'compiled'. Keep the old bytes
                    # and sequence for audit and retention, outside that lookup.
                    connection.execute(
                        "UPDATE job_events SET kind = 'invalidated_compilation' WHERE sequence = ?",
                        (sequence,),
                    )
                    counts["compilations invalidated"] += 1
                continue
            if kind == "submitted":
                _migrate_job_program(event["request"])
            else:
                _migrate_job_run(event)
            # WHY: History archive merges compare payload bytes for a shared run.
            if event != json.loads(payload):
                connection.execute(
                    "UPDATE job_events SET payload = ? WHERE sequence = ?",
                    (
                        json.dumps(event, allow_nan=False, separators=(",", ":")),
                        sequence,
                    ),
                )
                counts[kind] += 1


def _migrate_sessions(connection: sqlite3.Connection, counts: Counter[str]) -> None:
    for session_row_id, payload in _history_rows(
        connection,
        "SELECT rowid, session FROM sessions WHERE rowid > ? ORDER BY rowid LIMIT 32",
    ):
        with _input_context(f"sessions row {session_row_id}"):
            session = _parse_json_object(payload)
            for device in session["devices"]:
                if device["kind"] == "arm":
                    device["kind"] = "control_group"
            if session != json.loads(payload):
                connection.execute(
                    "UPDATE sessions SET session = ? WHERE rowid = ?",
                    (
                        json.dumps(session, allow_nan=False, separators=(",", ":")),
                        session_row_id,
                    ),
                )
                counts["sessions"] += 1


def _migrate_sqlite_history(source: Path, staged: Path, counts: Counter[str]) -> None:
    # WHY: Opening even a read-only WAL database can create shared-memory
    # files at the source. Recover and checkpoint only the offline copy.
    copies = {
        Path(f"{source}{suffix}"): Path(f"{staged}{suffix}")
        for suffix in ("", "-wal", "-journal")
    }

    def modification_times() -> dict[Path, int]:
        return {path: path.stat().st_mtime_ns for path in copies if path.exists()}

    before = modification_times()
    for path in before:
        if path.is_symlink() or not path.is_file():
            raise ValueError(f"Expected a regular file at {path}")
        shutil.copyfile(path, copies[path])
    if before != modification_times():
        raise ValueError("History changed during the copy. Stop all writers and retry.")
    with closing(sqlite3.connect(staged)) as connection, connection:
        connection.execute("PRAGMA trusted_schema = OFF")
        if connection.execute("PRAGMA journal_mode = DELETE").fetchone() != ("delete",):
            raise ValueError("Cannot checkpoint the copied history")
        connection.execute("PRAGMA foreign_keys = ON")
        counts["runs"] = connection.execute(
            "SELECT count(*) FROM job_submissions"
        ).fetchone()[0]
        _migrate_job_events(connection, counts)
        _migrate_sessions(connection, counts)
        if connection.execute("PRAGMA foreign_key_check").fetchone():
            raise ValueError("History has invalid references")
        if connection.execute("PRAGMA integrity_check").fetchall() != [("ok",)]:
            raise ValueError("History failed the SQLite integrity check")


def _convert_file(
    kind: InputKind, source: Path, staged: Path, counts: Counter[str], relative: Path
) -> None:
    if not source.is_file():
        raise ValueError(f"Expected a regular file at {source}")
    if kind == "history":
        _migrate_sqlite_history(source, staged, counts)
    elif kind == "profile" and source.suffix == ".toml":
        profile = _migrate_profile_toml(source.read_bytes().decode("utf-8"))
        staged.write_bytes(profile.encode("utf-8"))
        counts["profiles"] += 1
    elif kind == "job" or (
        kind == "configuration"
        and source.suffix == ".json"
        and relative.parent in (Path(), Path("controllers"))
    ):
        document = _parse_json_object(source.read_text(encoding="utf-8"))
        if kind == "job":
            document = _migrate_saved_job(document, counts)
        else:
            _migrate_configuration(document)
        staged.write_text(
            json.dumps(document, allow_nan=False, indent=2) + "\n", encoding="utf-8"
        )
        counts[kind] += 1
    elif relative == Path():
        raise ValueError(f"Unexpected {kind} file extension")
    else:
        shutil.copyfile(source, staged)
    staged.chmod(0o600)


def _convert_tree(
    kind: InputKind, source: Path, staged: Path, counts: Counter[str], relative: Path
) -> None:
    if source.is_symlink():
        raise ValueError(f"Refusing symlink {source}")
    if source.is_dir() and kind in ("configuration", "profile"):
        staged.mkdir(mode=0o700)
        for child in source.iterdir():
            _convert_tree(
                kind, child, staged / child.name, counts, relative / child.name
            )
    else:
        with _input_context(str(source)):
            _convert_file(kind, source, staged, counts, relative)


def migrate_control_groups(
    kind: InputKind, source: Path, *, output: Path | None = None
) -> None:
    if output is not None:
        targets = [output]
        if output.name.endswith(SQLITE_SIDECARS):
            raise ValueError("Output cannot be a SQLite sidecar")
        if kind == "history":
            targets.extend(Path(f"{output}{suffix}") for suffix in SQLITE_SIDECARS)
        if any(path.exists() or path.is_symlink() for path in targets):
            raise ValueError(
                "Choose a new output path without existing files or SQLite sidecars"
            )
        if output.resolve().is_relative_to(source.resolve()):
            raise ValueError("Output must be outside the source")
    counts: Counter[str] = Counter()
    with TemporaryDirectory(dir=output.parent if output else None) as directory:
        staged = Path(directory) / "converted"
        if staged.resolve().is_relative_to(source.resolve()):
            raise ValueError("Choose a temporary directory outside the source")
        _convert_tree(kind, source, staged, counts, Path())
        if not counts:
            raise ValueError(f"No {kind} records found at {source}")
        if output is not None:
            if staged.is_dir():
                staged.rename(output)
            else:
                output.hardlink_to(staged)
    result = f"Wrote {output}" if output else "Dry run (no output saved)"
    print(result, ", ".join(f"{name}={count}" for name, count in counts.items()))
