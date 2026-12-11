import shutil
import subprocess

from hebbian_rua import RuaClient


def main() -> None:
    assert callable(RuaClient)
    for command in (
        ["state", "--help"],
        ["debug", "traces", "--help"],
        ["auth", "--help"],
    ):
        subprocess.run(["rua", *command], check=True)
    for executable in ("hebbian-rua-server", "hebbian-rua-media", "so101"):
        if shutil.which(executable):
            raise RuntimeError(f"Unexpected executable in installation: {executable}")


if __name__ == "__main__":
    main()
