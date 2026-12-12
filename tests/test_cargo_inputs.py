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
    subprocess.run(["git", "init", "--quiet"], cwd=tmp_path, check=True)
    subprocess.run(["git", "add", "."], cwd=tmp_path, check=True)

    def checkout(timestamp: int, event: str = "pull_request") -> tuple[int, int]:
        for source in (client, server):
            os.utime(source, (timestamp, timestamp))
        os.utime(manifest, (timestamp + 1, timestamp + 1))
        subprocess.run(
            [sys.executable, str(RESTORE)],
            cwd=tmp_path,
            env=os.environ | {"GITHUB_EVENT_NAME": event},
            check=True,
        )
        return int(client.stat().st_mtime), int(server.stat().st_mtime)

    assert checkout(100, "push") == (100, 100)
    assert checkout(200) == (100, 100)
    assert manifest.stat().st_mtime == 101
    server.write_text("pub const VERSION: u8 = 2;")
    assert checkout(300) == (100, 300)
    server.write_text("pub const VERSION: u8 = 1;")
    assert checkout(400) == (100, 400)
    clippy.write_text("too-many-arguments-threshold = 5")
    assert checkout(500) == (500, 500)
    assert checkout(600, "schedule") == (600, 600)
