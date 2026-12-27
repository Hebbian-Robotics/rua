import hashlib
import io
import urllib.request
from pathlib import Path
from zipfile import ZIP_DEFLATED, ZipFile

import pytest
from rua_dev.robot_assets import prepare_robot_assets

REVISION = "a" * 40
ARCHIVE_STEM = f"so101-{REVISION}"

ASSET_CONTENTS = {
    "model/robot.urdf": b'<robot name="fixture"><link name="base"/></robot>\n',
    "model/base.stl": b"fixture mesh geometry\n",
    "model/LICENSE.txt": b"fixture model license\n",
    "model/README.md": b"fixture model attribution\n",
    "model/robot-assemblies.toml": b'joint_names = ["shoulder_pan"]\n',
    "model/robot-soft-gripper-camera.urdf": b'<robot name="optional"/>\n',
    "model/soft-gripper-camera/camera_mount.stl": b"fixture camera bracket\n",
    "profiles/arm.toml": b'robot = "fixture"\n',
}


def create_asset_source(repository: Path) -> tuple[Path, bytes]:
    (repository / "robots/so101").mkdir(parents=True)
    archive_buffer = io.BytesIO()
    with ZipFile(archive_buffer, "w", compression=ZIP_DEFLATED) as archive:
        for name, content in ASSET_CONTENTS.items():
            archive.writestr(f"{ARCHIVE_STEM}/source/{name}", content)
        archive.writestr(f"{ARCHIVE_STEM}/unrelated/private.txt", b"not a robot asset")
    archive_content = archive_buffer.getvalue()
    manifest = repository / "robots/so101/assets.toml"
    manifest.write_text(
        'repository = "fixture/so101"\n'
        f'revision = "{REVISION}"\n'
        '[directories]\nmodel = "source/model"\nprofiles = "source/profiles"\n\n[files]\n'
        + "".join(
            f'"{name}" = "{hashlib.sha256(content).hexdigest()}"\n'
            for name, content in ASSET_CONTENTS.items()
        )
    )
    cache = repository / ".cache/so101"
    cache.mkdir(parents=True)
    (cache / f"{ARCHIVE_STEM}.zip").write_bytes(archive_content)
    return manifest, archive_content


def test_cached_commit_prepares_exact_assets_and_repairs_tampering_offline(
    tmp_path: Path,
) -> None:
    create_asset_source(tmp_path)
    assets = prepare_robot_assets(tmp_path)
    destination = tmp_path / "robots/so101"
    assert {
        asset.relative_to(destination).as_posix(): asset.read_bytes()
        for asset in assets
    } == ASSET_CONTENTS
    assert not (tmp_path / "robots/so101/model/private.txt").exists()
    (tmp_path / "robots/so101/model/base.stl").write_bytes(b"unreviewed local edit")
    prepare_robot_assets(tmp_path)
    assert (
        tmp_path / "robots/so101/model/base.stl"
    ).read_bytes() == b"fixture mesh geometry\n"
    for cached_archive in (tmp_path / ".cache/so101").iterdir():
        cached_archive.unlink()
    assert {
        asset.relative_to(destination).as_posix(): asset.read_bytes()
        for asset in prepare_robot_assets(tmp_path)
    } == ASSET_CONTENTS


def test_setup_flags_unpinned_profiles_without_deleting_them(tmp_path: Path) -> None:
    create_asset_source(tmp_path)
    prepare_robot_assets(tmp_path)
    retired_profile = tmp_path / "robots/so101/profiles/retired.toml"
    retired_profile.write_text('robot = "retired"')
    with pytest.raises(ValueError, match="unpinned profile"):
        prepare_robot_assets(tmp_path)
    assert retired_profile.is_file()


def test_untrusted_download_does_not_replace_existing_geometry(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    create_asset_source(tmp_path)
    destination = tmp_path / "robots/so101/model"
    destination.mkdir()
    (destination / "robot.urdf").write_bytes(b"previous geometry")
    for cached_archive in (tmp_path / ".cache/so101").iterdir():
        cached_archive.unlink()

    def download_archive(url: str, timeout: int) -> io.BytesIO:
        return io.BytesIO(b"corrupt download")

    monkeypatch.setattr(urllib.request, "urlopen", download_archive)
    with pytest.raises(ValueError, match="Invalid robot asset archive"):
        prepare_robot_assets(tmp_path)
    assert (destination / "robot.urdf").read_bytes() == b"previous geometry"
    assert sorted(path.name for path in destination.iterdir()) == ["robot.urdf"]


def test_mismatched_asset_pin_rejects_the_entire_update(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    manifest, archive = create_asset_source(tmp_path)
    destination = tmp_path / "robots/so101/model"
    destination.mkdir()
    (destination / "robot.urdf").write_bytes(b"previous geometry")
    manifest.write_text(
        manifest.read_text().replace(
            hashlib.sha256(ASSET_CONTENTS["model/LICENSE.txt"]).hexdigest(), "0" * 64
        )
    )
    monkeypatch.setattr(
        urllib.request, "urlopen", lambda *args, **kwargs: io.BytesIO(archive)
    )
    with pytest.raises(ValueError, match="asset checksum"):
        prepare_robot_assets(tmp_path)
    assert (destination / "robot.urdf").read_bytes() == b"previous geometry"
    assert sorted(path.name for path in destination.iterdir()) == ["robot.urdf"]


def test_floating_revision_is_refused(tmp_path: Path) -> None:
    manifest, _ = create_asset_source(tmp_path)
    manifest.write_text(manifest.read_text().replace(f'"{REVISION}"', '"main"'))
    with pytest.raises(ValueError, match="full Git commit"):
        prepare_robot_assets(tmp_path)


@pytest.mark.parametrize(
    "filename",
    [
        "../outside.stl",
        "/outside.stl",
        "..\\outside.stl",
        "model/../../outside.stl",
        "profiles/../local/config.toml",
        "local/config.toml",
        "profiles/robot.urdf",
    ],
)
def test_asset_pin_cannot_write_outside_its_generated_directory(
    tmp_path: Path, filename: str
) -> None:
    manifest, _ = create_asset_source(tmp_path)
    # WHY: Literal TOML keys preserve backslashes for the traversal case.
    manifest.write_text(manifest.read_text() + f"'{filename}' = '{'0' * 64}'\n")
    with pytest.raises(ValueError, match="filename"):
        prepare_robot_assets(tmp_path)
    assert not (tmp_path / "robots/so101/model").exists()
    assert not (tmp_path / "robots/outside.stl").exists()


def test_nested_mesh_symlink_cannot_redirect_asset_preparation(tmp_path: Path) -> None:
    create_asset_source(tmp_path)
    destination = tmp_path / "robots/so101/model"
    destination.mkdir()
    outside = tmp_path / "outside"
    outside.mkdir()
    (destination / "soft-gripper-camera").symlink_to(outside, target_is_directory=True)
    with pytest.raises(ValueError, match="symlink"):
        prepare_robot_assets(tmp_path)
    assert not list(outside.iterdir())
