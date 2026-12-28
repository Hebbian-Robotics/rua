import os
import subprocess
import sys
from pathlib import Path

RESTORE = (
    Path(__file__).resolve().parents[1] / ".github/scripts/restore_cargo_inputs.py"
)


def test_cargo_reuses_only_unchanged_inputs_from_the_last_checkout(
    tmp_path: Path,
) -> None:
    (tmp_path / "Cargo.toml").write_text(
        '[workspace]\nmembers = ["client", "server"]\n'
    )
    client = tmp_path / "client/lib.rs"
    server = tmp_path / "server/lib.rs"
    for source in (client, server):
        source.parent.mkdir()
        source.write_text("pub const VERSION: u8 = 1;")
    manifest = client.with_name("Cargo.toml")
    manifest.write_text('[package]\nname = "client"\n')
    clippy = tmp_path / "clippy.toml"
    clippy.touch()
    viewer = tmp_path / "viewer.ts"
    viewer.touch()
    github_env = tmp_path / "github-env"
    subprocess.run(["git", "init", "--quiet"], cwd=tmp_path, check=True)
    subprocess.run(["git", "add", "."], cwd=tmp_path, check=True)

    def checkout(timestamp: int, event: str = "pull_request") -> tuple[int, int]:
        for source in (client, server):
            os.utime(source, (timestamp, timestamp))
        os.utime(manifest, (timestamp + 1, timestamp + 1))
        github_env.write_text("")
        subprocess.run(
            [sys.executable, str(RESTORE)],
            cwd=tmp_path,
            env=os.environ
            | {
                "GITHUB_EVENT_NAME": event,
                "GITHUB_JOB": "server-integration",
                "GITHUB_ENV": str(github_env),
            },
            check=True,
        )
        return int(client.stat().st_mtime), int(server.stat().st_mtime)

    assert checkout(100, "push") == (100, 100)
    server_cache = github_env.read_text()
    assert "RUA_SERVER_CACHE_KEY=" in server_cache
    viewer.write_text("export const version = 2;")
    assert checkout(200) == (100, 100)
    assert github_env.read_text() == server_cache
    assert manifest.stat().st_mtime == 101
    server.write_text("pub const VERSION: u8 = 2;")
    assert checkout(300) == (100, 300)
    assert github_env.read_text() != server_cache
    server.write_text("pub const VERSION: u8 = 1;")
    assert checkout(400) == (100, 400)
    assert github_env.read_text() == server_cache
    clippy.write_text("too-many-arguments-threshold = 5")
    assert checkout(500) == (500, 500)
    assert github_env.read_text() != server_cache
    assert checkout(600, "schedule") == (600, 600)
    assert not github_env.read_text()
