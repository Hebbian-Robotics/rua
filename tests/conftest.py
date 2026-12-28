import os
import shutil
from pathlib import Path

import pytest
from rua_dev.native_build import build_native_binary, build_server


def pytest_itemcollected(item: pytest.Item) -> None:
    if "server_binary" in getattr(item, "fixturenames", ()) and (
        item.get_closest_marker("server") is None
    ):
        item.add_marker(pytest.mark.server)


def supplied_binary(variable: str) -> Path | None:
    # WHY: Validation builds once before spawning workers and passes that exact binary.
    if supplied := os.environ.get(variable):
        binary_path = Path(supplied).resolve()
        if not binary_path.is_file():
            pytest.fail(f"{variable} does not exist: {binary_path}")
        return binary_path
    if shutil.which("cargo") is None:
        pytest.skip("cargo is not installed")
    return None


@pytest.fixture(scope="session")
def server_binary() -> Path:
    return supplied_binary("HEBBIAN_RUA_SERVER") or build_server()


@pytest.fixture(scope="session")
def rotary_driver_binary() -> Path:
    return supplied_binary("HEBBIAN_RUA_ROTARY_DRIVER") or build_native_binary(
        "hebbian-rua-server",
        "rotary_driver",
        working_directory=Path(__file__).resolve().parents[1],
        example=True,
    )
