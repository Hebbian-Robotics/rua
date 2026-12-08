import hashlib
import subprocess
from pathlib import Path
from zipfile import ZipFile

import pytest
import tomli_w
from rua_dev.bundle import NativeComponentWheels, assemble_bundle
from rua_dev.generated import check_generated_files
from rua_dev.packaging import stage_robot_assets


def test_release_assets_exclude_tracked_installation_profiles(tmp_path: Path) -> None:
    repository = tmp_path / "repository"
    repository.mkdir()
    subprocess.run(["git", "init", "--quiet"], cwd=repository, check=True)
    public_profile = Path("robots/so101/profiles/so101.toml")
    local_profile = Path("robots/so101/local/calibration/bench.toml")
    for profile, profile_content in [
        (public_profile, 'name = "public"\n'),
        (local_profile, 'name = "local"\n'),
    ]:
        (repository / profile).parent.mkdir(parents=True)
        (repository / profile).write_text(profile_content)
    (repository / ".gitignore").write_text("/robots/*/local/\n")
    subprocess.run(["git", "add", "--force", "robots"], cwd=repository, check=True)

    destination = tmp_path / "release-assets"
    stage_robot_assets(repository, destination)

    assert (destination / public_profile).read_text() == 'name = "public"\n'
    assert not (destination / "robots/so101/local").exists()


@pytest.mark.parametrize(
    "change", ["unstaged", "staged-with-clean-worktree", "untracked"]
)
def test_generated_file_check_rejects_uncommitted_output(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, change: str
) -> None:
    # WHY: Use a real repository: the integration risk is overlooking staged or new outputs.
    subprocess.run(["git", "init", "--quiet", str(tmp_path)], check=True)
    generated_path = tmp_path / "generated.txt"
    generated_path.write_text("committed\n")
    subprocess.run(["git", "add", "generated.txt"], cwd=tmp_path, check=True)
    subprocess.run(
        [
            "git",
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "Fixture",
        ],
        cwd=tmp_path,
        check=True,
    )
    monkeypatch.chdir(tmp_path)
    (tmp_path / "unrelated.txt").write_text("unrelated work")
    check_generated_files([Path("generated.txt")])
    match change:
        case "unstaged" | "staged-with-clean-worktree":
            generated_path.write_text("changed\n")
            if change == "staged-with-clean-worktree":
                subprocess.run(["git", "add", "generated.txt"], check=True)
                generated_path.write_text("committed\n")
            with pytest.raises(subprocess.CalledProcessError):
                check_generated_files([Path("generated.txt")])
        case "untracked":
            (tmp_path / "new-generated.txt").write_text("new output\n")
            with pytest.raises(RuntimeError, match="Generated files are not committed"):
                check_generated_files(
                    [Path("generated.txt"), Path("new-generated.txt")]
                )


@pytest.mark.parametrize("matching_wheels", [0, 1, 2])
def test_native_bundle_requires_one_unambiguous_build_artifact(
    tmp_path: Path, matching_wheels: int
) -> None:
    from rua_dev.packaging import built_wheel

    for architecture in ["x86_64", "aarch64"][:matching_wheels]:
        (
            tmp_path / f"hebbian_rua_server-0.1.0-py3-none-linux_{architecture}.whl"
        ).touch()
    (tmp_path / "hebbian_rua_server-0.0.9-py3-none-linux_x86_64.whl").touch()
    (tmp_path / "hebbian_rua_media-0.1.0-py3-none-linux_x86_64.whl").touch()
    if matching_wheels == 1:
        assert built_wheel(tmp_path, "hebbian_rua_server", "0.1.0").name == (
            "hebbian_rua_server-0.1.0-py3-none-linux_x86_64.whl"
        )
    else:
        with pytest.raises(ValueError, match="Expected one hebbian_rua_server"):
            built_wheel(tmp_path, "hebbian_rua_server", "0.1.0")


def test_failed_bundle_assembly_preserves_previous_release(tmp_path: Path) -> None:
    repository = tmp_path / "source"
    repository.mkdir()
    (repository / "pyproject.toml").write_text(
        '[project]\nname = "hebbian-rua"\nversion = "0.1.0"\n'
    )
    (repository / "hebbian_rua").mkdir()
    (repository / "hebbian_rua/__init__.py").write_text("")
    (repository / "schemas").mkdir()
    (repository / "schemas/sim-plant.schema.json").write_text("{}")
    (repository / "robots/so101").mkdir(parents=True)
    model_assets = {
        "robot.urdf": b"stock robot geometry",
        "LICENSE.txt": b"model license",
        "README.md": b"model provenance",
        "soft-gripper-camera/finger.stl": b"soft gripper geometry",
    }
    (repository / "robots/so101/assets.toml").write_text(
        tomli_w.dumps(
            {
                "repository": "fixture/so101",
                "revision": "0" * 40,
                "asset_directory": "robot",
                "files": {
                    name: hashlib.sha256(content).hexdigest()
                    for name, content in model_assets.items()
                },
            }
        )
    )
    profile_path = "robots/so101/profiles/so101.toml"
    (repository / profile_path).parent.mkdir()
    (repository / profile_path).write_text('name = "so101"\n')
    for filename in ("README.md", "LICENSE"):
        (repository / filename).write_text("Release fixture\n")
    server_wheel = tmp_path / "hebbian_rua_server-0.1.0-py3-none-linux_x86_64.whl"
    media_wheel = tmp_path / "hebbian_rua_media-0.1.0-py3-none-linux_x86_64.whl"
    cli_wheel = tmp_path / "hebbian_rua_cli-0.1.0-py3-none-linux_x86_64.whl"
    native_wheels = NativeComponentWheels(
        server=server_wheel, media=media_wheel, cli=cli_wheel
    )
    with ZipFile(server_wheel, "w") as archive:
        archive.writestr(
            "hebbian_rua_server-0.1.0.data/scripts/hebbian-rua-server",
            b"server executable",
        )
        archive.writestr(
            f"hebbian_rua_server-0.1.0.data/data/share/hebbian-rua/{profile_path}",
            (repository / profile_path).read_bytes(),
        )
        for filename, content in model_assets.items():
            archive.writestr(
                f"hebbian_rua_server-0.1.0.data/data/share/hebbian-rua/robots/so101/model/{filename}",
                content,
            )
    with ZipFile(media_wheel, "w") as archive:
        archive.writestr(
            "hebbian_rua_media-0.1.0.data/scripts/hebbian-rua-media",
            b"media executable",
        )
    with ZipFile(cli_wheel, "w") as archive:
        archive.writestr(
            "hebbian_rua_cli-0.1.0.data/scripts/hebbian-rua", b"cli executable"
        )
    output_directory = tmp_path / "dist"
    sdk_wheel = tmp_path / "hebbian_rua-0.1.0-cp312-abi3-linux_x86_64.whl"
    with ZipFile(sdk_wheel, "w") as archive:
        archive.writestr(
            "hebbian_rua-0.1.0.dist-info/WHEEL", "Tag: cp312-abi3-linux_x86_64\n"
        )
    release = assemble_bundle(repository, sdk_wheel, native_wheels, output_directory)
    previous_release = release.read_bytes()
    with ZipFile(release) as archive:
        assert (
            archive.read("hebbian_rua-0.1.0.data/scripts/hebbian-rua-media")
            == b"media executable"
        )
        assert (
            archive.read("hebbian_rua-0.1.0.data/scripts/hebbian-rua")
            == b"cli executable"
        )
        assert (
            archive.read(
                f"hebbian_rua-0.1.0.data/data/share/hebbian-rua/{profile_path}"
            )
            == (repository / profile_path).read_bytes()
        )
        model_prefix = (
            "hebbian_rua-0.1.0.data/data/share/hebbian-rua/robots/so101/model/"
        )
        assert archive.read(model_prefix + "robot.urdf") == b"stock robot geometry"
        assert (
            archive.read(model_prefix + "soft-gripper-camera/finger.stl")
            == b"soft gripper geometry"
        )
    with ZipFile(media_wheel, "w") as archive:
        archive.writestr(
            "hebbian_rua_media-0.1.0.data/scripts/hebbian-rua-server",
            b"conflicting executable",
        )
    with pytest.raises(ValueError, match="Conflicting bundled wheel file"):
        assemble_bundle(repository, sdk_wheel, native_wheels, output_directory)
    assert release.read_bytes() == previous_release
    assert list(output_directory.iterdir()) == [release]
