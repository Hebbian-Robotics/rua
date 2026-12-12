import gzip
import json
import subprocess
import sys
from pathlib import Path

import pytest

TRACE_ANALYZER = (
    Path(__file__).resolve().parents[1] / "scripts" / "estimate_following_lag.py"
)


def timing_report(trace: Path) -> str:
    return subprocess.run(
        [
            sys.executable,
            str(TRACE_ANALYZER),
            "--timing",
            "--deadline-ms",
            "200",
            str(trace),
        ],
        check=True,
        capture_output=True,
        text=True,
    ).stdout


def test_timing_report_counts_recorded_uncapped_intervals(tmp_path: Path) -> None:
    trace = tmp_path / "controller.jsonl.gz"
    with gzip.open(trace, "wt", encoding="utf-8") as compressed_trace:
        for cycle, seconds, actual_interval in [
            (4, 0.02, 0.02),
            (5, 0.22, 0.20),
            (8, 0.70, 0.21),
        ]:
            row = {
                "cycle": cycle,
                "seconds": seconds,
                "cycleSeconds": 0.02,
                "timings": {"actualCycleSeconds": actual_interval},
            }
            compressed_trace.write(json.dumps(row) + "\n")

    report = timing_report(trace)

    assert "3 recorded cycles, 2 missing between rows" in report
    assert "max 210.000 ms (3 samples)" in report
    assert "Actual intervals over 200 ms: 1/3" in report


def test_timing_report_requires_measured_cycle_intervals(tmp_path: Path) -> None:
    trace = tmp_path / "missing-interval.jsonl"
    trace.write_text('{"cycle": 1, "seconds": 0.02, "timings": {}}\n', encoding="utf-8")
    with pytest.raises(subprocess.CalledProcessError) as error:
        timing_report(trace)
    assert "line 1: missing actualCycleSeconds" in error.value.stderr
