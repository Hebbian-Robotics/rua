import os
from pathlib import Path

import pytest

from hebbian_rua.client.environment import load_environment


def test_parent_environment_file_supplies_only_values_not_already_exported(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    exported_variable = "HEBBIAN_TEST_EXPORTED_CREDENTIAL"
    file_only_variable = "HEBBIAN_TEST_FILE_CREDENTIAL"
    monkeypatch.setenv(exported_variable, "exported")
    # WHY: Register restoration before dotenv sets the initially absent variable.
    monkeypatch.setenv(file_only_variable, "")
    monkeypatch.delenv(file_only_variable)
    (tmp_path / ".env").write_text(
        f"{exported_variable}=from-parent\n{file_only_variable}=from-parent\n"
    )
    nested = tmp_path / "work" / "run"
    nested.mkdir(parents=True)
    monkeypatch.chdir(nested)
    assert load_environment() == tmp_path / ".env"
    assert os.environ[exported_variable] == "exported"
    assert os.environ[file_only_variable] == "from-parent"
