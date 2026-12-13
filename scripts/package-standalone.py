import hashlib
import shutil
import stat
import sys
import tarfile
import tempfile
from pathlib import Path, PurePosixPath
from zipfile import ZipFile


def package(wheel: Path, platform_name: str, output: Path) -> Path:
    output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output) as temporary:
        root = Path(temporary)
        with ZipFile(wheel) as source:
            for entry in source.infolist():
                if entry.is_dir():
                    continue
                path = PurePosixPath(entry.filename)
                if path.is_absolute() or ".." in path.parts:
                    raise ValueError("Invalid release wheel path")
                is_client_data = path.parts[0].endswith(".data") and (
                    path.parts[1:] in (("scripts", "hebbian-rua"), ("scripts", "rua"))
                    or path.parts[1:4] == ("data", "share", "hebbian-rua-cli")
                )
                is_repaired_library = any(
                    part.endswith(".libs") or part == ".dylibs" for part in path.parts
                )
                if not (is_client_data or is_repaired_library):
                    continue
                destination = root.joinpath(*path.parts)
                destination.parent.mkdir(parents=True, exist_ok=True)
                with source.open(entry) as reader, destination.open("wb") as writer:
                    shutil.copyfileobj(reader, writer)
                destination.chmod(stat.S_IMODE(entry.external_attr >> 16) or 0o644)
        (client,) = (
            *root.glob("*.data/scripts/hebbian-rua"),
            *root.glob("*.data/scripts/rua"),
        )
        client.chmod(0o755)
        (root / "bin").mkdir()
        (root / "bin/rua").symlink_to(Path("..") / client.relative_to(root))
        shutil.copyfile(Path(__file__).with_name("install.sh"), root / "install.sh")
        archive = output / f"rua-{platform_name}.tar.gz"
        with tarfile.open(archive, "w:gz") as bundle:
            for path in sorted(root.iterdir()):
                bundle.add(path, arcname=path.name)
        with archive.open("rb") as stream:
            digest = hashlib.file_digest(stream, "sha256").hexdigest()
        archive.with_suffix(".gz.sha256").write_text(f"{digest}  {archive.name}\n")
        return archive


if __name__ == "__main__":
    wheel_file, platform, output_directory = sys.argv[1:]
    print(package(Path(wheel_file), platform, Path(output_directory)))
