import gzip
import json
import subprocess
from pathlib import Path

from tests.fixture_server import (
    REPOSITORY_ROOT,
    server_process,
    wait_until_server_live,
)


def test_cli_pulls_same_named_traces_by_id_and_with_pull_all(
    tmp_path: Path, server_binary: Path
) -> None:
    trace_directory = tmp_path / "traces"
    trace_name = "shared.jsonl"
    expected_payloads = {"left": b'{"arm":"left"}\n', "right": b'{"arm":"right"}\n'}
    for arm, payload in expected_payloads.items():
        arm_directory = trace_directory / arm
        arm_directory.mkdir(parents=True)
        (arm_directory / trace_name).write_bytes(payload)

    with server_process(
        server_binary,
        "--trace-directory",
        str(trace_directory),
        profile=REPOSITORY_ROOT / "examples/mujoco_sim/profiles/bimanual.toml",
        arms=tuple(expected_payloads),
    ) as server:
        server = server.http_server()
        wait_until_server_live(server)

        def run_trace_command(*arguments: str) -> str:
            result = subprocess.run(
                [
                    "cargo",
                    "run",
                    "--locked",
                    "--quiet",
                    "--package",
                    "hebbian-rua",
                    "--bin",
                    "hebbian-rua",
                    "--",
                    "--server",
                    server,
                    "traces",
                    *arguments,
                ],
                cwd=REPOSITORY_ROOT,
                check=True,
                stdout=subprocess.PIPE,
                text=True,
                timeout=180,
            )
            return result.stdout

        listing = json.loads(run_trace_command("list"))
        trace_ids = [trace["id"] for trace in listing if trace["name"] == trace_name]
        assert len(trace_ids) == len(set(trace_ids)) == 2
        for mode, selection in (("explicit", trace_ids), ("all", [])):
            output_directory = tmp_path / mode
            reported_paths = json.loads(
                run_trace_command("pull", *selection, "--output", str(output_directory))
            )
            expected_paths = {
                output_directory / f"{trace_id}.jsonl.gz" for trace_id in trace_ids
            }
            assert len(reported_paths) == len(set(reported_paths))
            if selection:
                assert {Path(path) for path in reported_paths} == expected_paths
            else:
                assert {Path(path) for path in reported_paths} == {
                    output_directory / f"{trace['id']}.jsonl.gz" for trace in listing
                }
            assert {
                gzip.decompress(path.read_bytes()) for path in expected_paths
            } == set(expected_payloads.values())
