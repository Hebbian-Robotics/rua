import json
import shutil
import sqlite3
from contextlib import closing
from pathlib import Path

import pytest
from rua_dev.control_group_migration import migrate_control_groups


def test_profile_keeps_mount_instructions_and_user_defined_names(
    tmp_path: Path,
) -> None:
    source = tmp_path / "pair.toml"
    source.write_text(
        "# Measure both arms before use\n"
        "'arms' = ['arm', 'arms']\n"
        'urdf_naming = "arm_prefixed"\n'
        "[backends.arms]\n"
        "settings = { arm = 'arms', arms = ['arm'] }\n"
    )
    output = tmp_path / "new.toml"
    migrate_control_groups("profile", source, output=output)
    assert output.read_text() == (
        "# Measure both arms before use\n"
        "'control_groups' = ['arm', 'arms']\n"
        'urdf_naming = "group_prefixed"\n'
        "[backends.arms]\n"
        "settings = { arm = 'arms', arms = ['arm'] }\n"
    )


def test_configuration_preserves_exclusions_retirement_and_robot_identity(
    tmp_path: Path,
) -> None:
    store = tmp_path / "configuration"
    (store / "controllers").mkdir(parents=True)
    (store / "controllers/generation").write_text("21")
    (store / "controllers/main.json").write_text(
        """{
          "controller":"main", "revision":8, "retired_unix_millis":123,
          "provisioning":{"storage_id":"original","deployment":{"mode":"hardware"},
            "arms":{"arm":{"source":"profile","profile":"pair","profile_arm":"arms"},
                    "arms":{"source":"registered","serial":"USB_A"}}}
        }"""
    )
    (store / "main.json").write_text(
        """{
          "revision":4, "verified_revision":2,
          "configuration":{"arms":{"arm":{}},
            "cameras":{"arm":{"placement":{"kind":"wrist","arm":"arm"}}}},
          "verified_configuration":{"arms":{"arms":{"serial":"USB_A"}}},
          "provisioning":{"arms":{"arm":{},"arms":{"serial":"USB_A"}}}
        }"""
    )
    (store / "robots/current").mkdir(parents=True)
    (store / "robots/current/main").write_text("robot-id")
    composition = b'{"host":{"kind":"stand_in"},"arms":{"arms":{}},"cameras":{}}'
    (store / "robots/robot-id.json").write_bytes(composition)
    output = tmp_path / "converted"
    migrate_control_groups("configuration", store, output=output)
    assert (output / "controllers/generation").read_text() == "21"
    assert json.loads((output / "controllers/main.json").read_text()) == {
        "controller": "main",
        "revision": 8,
        "retired_unix_millis": 123,
        "provisioning": {
            "storage_id": "original",
            "deployment": {"mode": "hardware"},
            "control_groups": {
                "arm": {
                    "source": "profile",
                    "profile": "pair",
                    "profile_control_group": "arms",
                },
                "arms": {"source": "registered", "serial": "USB_A"},
            },
        },
    }
    assert json.loads((output / "main.json").read_text()) == {
        "revision": 4,
        "verified_revision": 2,
        "configuration": {
            "control_groups": {"arm": {}},
            "cameras": {"arm": {"placement": {"kind": "wrist", "arm": "arm"}}},
        },
        "verified_configuration": {"control_groups": {"arms": {"serial": "USB_A"}}},
        "provisioning": {"control_groups": {"arm": {}, "arms": {"serial": "USB_A"}}},
    }
    assert (output / "robots/current/main").read_text() == "robot-id"
    assert (output / "robots/robot-id.json").read_bytes() == composition


def test_conflicting_selectors_never_publish_a_partial_store(tmp_path: Path) -> None:
    store = tmp_path / "configuration"
    store.mkdir()
    (store / "first.json").write_text('{"arms":{"arm":{}}}')
    (store / "other.json").write_text(
        '{"arms":{"arms":{}},"control_groups":{"other":{}}}'
    )
    output = tmp_path / "converted"
    with pytest.raises(ValueError, match=r"other\.json.*both arms and control_groups"):
        migrate_control_groups("configuration", store, output=output)
    assert not output.exists()
    assert (store / "first.json").read_text() == '{"arms":{"arm":{}}}'


def test_old_compilation_recovers_only_job_source(tmp_path: Path) -> None:
    saved = tmp_path / "compilation.json"
    saved.write_text(
        """{"schema_version":7,"compilation_id":"expired",
            "source":{"steps":[{"arms":{"arms":{"kind":"rehome"}}}]},
            "compiled":{"steps":[{"kind":"single_arm","arm":"arms"}]}}"""
    )
    output = tmp_path / "job.json"
    migrate_control_groups("job", saved, output=output)
    assert json.loads(output.read_text()) == {
        "steps": [{"control_groups": {"arms": {"kind": "rehome"}}}]
    }
    with pytest.raises(ValueError, match="new output path"):
        migrate_control_groups("job", output, output=saved)
    assert json.loads(saved.read_text())["schema_version"] == 7


@pytest.mark.parametrize(
    ("payload", "reason"),
    [
        ('{"schema_version":9,"source":{"steps":[]}}', "Unsupported compilation"),
        ('{"compiled":{},"source":{"steps":[]}}', "Unsupported compilation"),
        (
            '{"schema_version":7,"source":{"steps":[],"compiled":{}}}',
            "standalone job source",
        ),
        ('{"steps":[{"arms":{"arm":{},"arm":{}}}]}', "Duplicate JSON field"),
    ],
)
def test_ambiguous_jobs_are_never_published(
    tmp_path: Path, payload: str, reason: str
) -> None:
    source = tmp_path / "job.json"
    source.write_text(payload)
    output = tmp_path / "converted.json"
    with pytest.raises(ValueError, match=reason):
        migrate_control_groups("job", source, output=output)
    assert not output.exists()


def test_saved_trace_keeps_lineage_and_original_request_fingerprint(
    tmp_path: Path,
) -> None:
    trace = tmp_path / "trace.json"
    trace.write_text(
        """{
          "submission":{"request_fingerprint":"keep","purpose":"arm","request":{
            "kind":"continue","prior_job_run_id":"parent","expected_revisions":{"arms":4},
            "remaining":{"steps":[{"arms":{"arms":{"kind":"rehome"}}}]}}},
          "compilation":{"schema_version":7,"compilation_id":"expired"},
          "run":{"id":"child","compilation_id":"expired","arms":["arms"],
            "continuation":{"prior_job_run_id":"parent","parent_attempted_steps":2},
            "requested_steps":[],"steps":[],"phase":{"state":"stopped","failure":{
              "stage":"preparation","step":0,"arm":"arms","reason":"arm_busy","detail":"arm busy"}}}
        }"""
    )
    output = tmp_path / "converted.json"
    migrate_control_groups("job", trace, output=output)
    migrated = json.loads(output.read_text())
    assert migrated["compilation"] is None
    assert migrated["submission"]["request_fingerprint"] == "keep"
    assert migrated["submission"]["request"] == {
        "kind": "continue",
        "prior_job_run_id": "parent",
        "expected_revisions": {"arms": 4},
        "remaining": {"steps": [{"control_groups": {"arms": {"kind": "rehome"}}}]},
    }
    assert migrated["run"]["compilation_id"] == "expired"
    assert migrated["run"]["continuation"] == {
        "prior_job_run_id": "parent",
        "parent_attempted_steps": 2,
    }
    assert migrated["run"]["phase"]["failure"] == {
        "stage": "preparation",
        "step": 0,
        "control_group": "arms",
        "reason": "control_group_busy",
        "detail": "arm busy",
    }


def _offline_history(directory: Path) -> Path:
    source = directory / "history.sqlite3"
    active = directory / "active.sqlite3"
    with closing(sqlite3.connect(active)) as database:
        database.executescript(
            """
            PRAGMA journal_mode = WAL;
            CREATE TABLE job_submissions (run_id TEXT PRIMARY KEY, robot_id TEXT, session_id TEXT);
            CREATE TABLE job_events (sequence INTEGER PRIMARY KEY, run_id TEXT REFERENCES job_submissions,
                                    received_unix_nano TEXT, kind TEXT, payload TEXT CHECK(json_valid(payload)));
            CREATE TABLE agent_events (sequence INTEGER PRIMARY KEY, task_id TEXT, payload TEXT);
            CREATE TABLE sessions (session_id TEXT PRIMARY KEY, ended_unix_nano INTEGER,
                                   session TEXT, accounts TEXT);
            """
        )
        search_schema = (
            Path(__file__).parents[1] / "server-core/src/runtime/history_search.sql"
        )
        database.executescript(search_schema.read_text())
        database.executescript(
            """
            INSERT INTO job_submissions VALUES ('job','robot','session'),('live','robot','session');
            INSERT INTO job_events VALUES
                (1,'job','11','submitted','{"purpose":"Move","request_fingerprint":"original","request":{
                    "kind":"source","job":{"steps":[{"arms":{"arm":{"kind":"rehome"}}}]},
                    "expected_revisions":{"arm":2,"arms":5}}}'),
                (2,'job','12','compiled','{"schema_version":7,"compilation_id":"old"}'),
                (3,'job','13','run_state','{"id":"job","arms":["arm"],"compilation_id":"old",
                    "requested_steps":[{"arms":{"arm":{"kind":"rehome"}}}],
                    "steps":[[{"arm":"arm","record":{"command":{"kind":"move","group_id":"pair"},
                        "phase":{"kind":"outcome_unknown","finished_unix_nano":"13"}}}]],
                    "phase":{"state":"stopped","failure":{"stage":"admission_unknown","step":0,"detail":"Lost"}}}'),
                (4,'live','14','submitted','{"request_fingerprint":"interactive","request":{"kind":"interactive","arm":"arms"}}'),
                (5,'live','15','rejected','"arm busy"');
            INSERT INTO agent_events VALUES
                (1,'task','{"event":{"kind":"tool_result","result":{"arm":"arms","arms":{},"group_id":5}}}');
            INSERT INTO sessions VALUES ('session',16,
                '{"id":"session","workspace_id":"workspace","devices":[{"kind":"arm","name":"arm"},{"kind":"camera","name":"arms"}],
                "phase":{"state":"ended","reason":"controller_offline","ended_unix_nano":"16"}}',
                '[{"issuer":"issuer","subject":"user"}]');
            """
        )
        # WHY: Freeze a database whose newest outcomes are still in the WAL.
        shutil.copyfile(active, source)
        shutil.copyfile(f"{active}-wal", f"{source}-wal")
    return source


def test_offline_history_keeps_evidence_without_replaying_or_promoting_jobs(
    tmp_path: Path,
) -> None:
    source = _offline_history(tmp_path)
    original = {path.name: path.read_bytes() for path in tmp_path.iterdir()}
    migrate_control_groups("history", source)
    assert {path.name: path.read_bytes() for path in tmp_path.iterdir()} == original
    output = tmp_path / "converted.sqlite3"
    migrate_control_groups("history", source, output=output)
    assert source.read_bytes() == original["history.sqlite3"]
    assert Path(f"{source}-wal").read_bytes() == original["history.sqlite3-wal"]
    with closing(sqlite3.connect(output)) as database:
        assert database.execute(
            "SELECT * FROM job_submissions ORDER BY run_id"
        ).fetchall() == [("job", "robot", "session"), ("live", "robot", "session")]
        assert (
            database.execute(
                "SELECT sequence FROM job_events WHERE kind='compiled'"
            ).fetchall()
            == []
        )
        assert database.execute(
            "SELECT rowid FROM job_event_text WHERE job_event_text MATCH 'Lost'"
        ).fetchall() == [(3,)]
        events = dict(database.execute("SELECT sequence,payload FROM job_events"))
        submission = json.loads(events[1])
        assert submission["request_fingerprint"] == "original"
        assert submission["request"]["expected_revisions"] == {"arm": 2, "arms": 5}
        assert submission["request"]["job"]["steps"] == [
            {"control_groups": {"arm": {"kind": "rehome"}}}
        ]
        assert events[2] == '{"schema_version":7,"compilation_id":"old"}'
        run = json.loads(events[3])
        assert run["control_groups"] == ["arm"]
        assert run["steps"][0][0] == {
            "control_group": "arm",
            "record": {
                "command": {"kind": "move", "synchronized_move_id": "pair"},
                "phase": {"kind": "outcome_unknown", "finished_unix_nano": "13"},
            },
        }
        assert run["phase"]["failure"]["stage"] == "admission_unknown"
        assert json.loads(events[4])["request"] == {
            "kind": "interactive",
            "control_group": "arms",
        }
        assert events[5] == '"arm busy"'
        assert database.execute("SELECT payload FROM agent_events").fetchone()[0] == (
            '{"event":{"kind":"tool_result","result":{"arm":"arms","arms":{},"group_id":5}}}'
        )
        session, accounts, ended = database.execute(
            "SELECT session,accounts,ended_unix_nano FROM sessions"
        ).fetchone()
        assert accounts == '[{"issuer":"issuer","subject":"user"}]'
        assert ended == 16
        assert json.loads(session) == {
            "id": "session",
            "workspace_id": "workspace",
            "devices": [
                {"kind": "control_group", "name": "arm"},
                {"kind": "camera", "name": "arms"},
            ],
            "phase": {
                "state": "ended",
                "reason": "controller_offline",
                "ended_unix_nano": "16",
            },
        }
