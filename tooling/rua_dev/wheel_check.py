import os
import subprocess
from pathlib import Path


def check_wheel(wheel: Path, *, dependency_lock: Path | None = None) -> None:
    import tempfile

    with tempfile.TemporaryDirectory(prefix="rua-wheel-check-") as directory:
        environment = Path(directory) / "environment"
        subprocess.run(["uv", "venv", str(environment)], check=True)
        python = environment / "bin/python"
        install = [
            "uv",
            "pip",
            "install",
            "--python",
            str(python),
            "--only-binary",
            ":all:",
        ]
        if dependency_lock is not None:
            subprocess.run([*install, "-r", str(dependency_lock)], check=True)
        subprocess.run([*install, str(wheel)], check=True)
        subprocess.run(
            [str(python), "-I", str(Path(__file__).with_name("bundle_smoke.py"))],
            cwd=directory,
            env=os.environ | {"PATH": f"{environment / 'bin'}:/usr/bin:/bin"},
            check=True,
        )
