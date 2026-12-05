import argparse
import gzip
import itertools
import json
import math
from pathlib import Path

import numpy as np

# WHY: Slower commands are dominated by static tracking error.
MINIMUM_MOVING_SPEED_RADIANS_PER_SECOND = 0.2
MAXIMUM_CRUISE_ACCELERATION_RADIANS_PER_SECOND_SQUARED = 1.0
SPEED_BANDS = [0.2, 0.75, 1.5, 2.0, 2.4, 10.0]
PEAK_WINDOW_CYCLES = 5


def read_trace(path: Path) -> dict[str, np.ndarray]:
    rows = [json.loads(line) for line in path.read_text().splitlines() if line]
    return {
        "time": np.array([row["readTime"] for row in rows]),
        "command": np.array([row["command"] for row in rows]),
        "positions": np.array([row["positions"] for row in rows]),
    }


def best_delay(time: np.ndarray, command: np.ndarray, measured: np.ndarray) -> float:
    moving = (
        np.abs(np.gradient(command, time)) > MINIMUM_MOVING_SPEED_RADIANS_PER_SECOND
    )
    candidates = np.arange(0.0, 0.3, 0.002)
    costs = [
        np.mean((measured[moving] - np.interp(time - d, time, command)[moving]) ** 2)
        for d in candidates
    ]
    return float(candidates[int(np.argmin(costs))])


def report_joint(traces: list[dict[str, np.ndarray]], joint: int) -> None:
    errors, velocities, delays = [], [], []
    peak_speed = 0.0
    for trace in traces:
        time = trace["time"]
        command = trace["command"][:, joint]
        measured = trace["positions"][:, joint]
        velocity = np.gradient(command, time)
        acceleration = np.gradient(velocity, time)
        cruising = (np.abs(velocity[:-1]) > MINIMUM_MOVING_SPEED_RADIANS_PER_SECOND) & (
            np.abs(acceleration[:-1])
            < MAXIMUM_CRUISE_ACCELERATION_RADIANS_PER_SECOND_SQUARED
        )
        errors.append((command[:-1] - measured[1:])[cruising])
        velocities.append(velocity[:-1][cruising])
        if cruising.sum() >= 10:
            delays.append(best_delay(time, command, measured))
        if len(time) > PEAK_WINDOW_CYCLES:
            reached = np.abs(
                measured[PEAK_WINDOW_CYCLES:] - measured[:-PEAK_WINDOW_CYCLES]
            ) / (time[PEAK_WINDOW_CYCLES:] - time[:-PEAK_WINDOW_CYCLES])
            peak_speed = max(peak_speed, float(reached.max()))
    error = np.concatenate(errors)
    velocity = np.concatenate(velocities)
    print(f"joint {joint}: peak reached speed {peak_speed:.2f} rad/s")
    if error.size < 10:
        print("  too few cruise samples")
        return
    if (velocity > 0).any() and (velocity < 0).any():
        lag, offset = np.polyfit(velocity, error, 1)
    else:
        lag, offset = float(np.median(error / velocity)), 0.0
    print(
        f"  following_lag_seconds {lag:.3f} "
        f"(error = lag * velocity {offset:+.3f} rad, {error.size} cruise samples)"
    )
    speed = np.abs(velocity)
    per_sample_lag = (error - offset) / velocity
    for low, high in itertools.pairwise(SPEED_BANDS):
        band = (speed >= low) & (speed < high)
        if band.sum() >= 5:
            print(
                f"    {low:.2f}-{high:.2f} rad/s: lag median "
                f"{np.median(per_sample_lag[band]):.3f} s, n={band.sum()}"
            )
    print(f"  cross-correlation delay per run: {np.round(delays, 3)} s")


def report_timing(path: Path, deadline_ms: float | None) -> None:
    phase_fields = {
        "Actual cycle interval": "actualCycleSeconds",
        "Feedback read": "feedbackReadSeconds",
        "Policy inference": "policyInferenceSeconds",
        "Command write": "commandWriteSeconds",
    }
    timing_samples: dict[str, list[float]] = {label: [] for label in phase_fields}
    timestamp_intervals: list[float] = []
    recorded_rows = missing_rows = 0
    previous_cycle: int | None = None
    previous_seconds: float | None = None
    open_trace = gzip.open if path.suffix == ".gz" else open
    with open_trace(path, "rt", encoding="utf-8") as trace:
        for line_number, line in enumerate(trace, start=1):
            if not line.strip():
                continue
            try:
                row = json.loads(line)
                cycle = row["cycle"]
                seconds = row["seconds"]
                if previous_cycle is not None and previous_seconds is not None:
                    gap = cycle - previous_cycle
                    if gap <= 0:
                        raise ValueError("cycle numbers must increase")
                    missing_rows += gap - 1
                    if gap == 1:
                        timestamp_intervals.append(seconds - previous_seconds)
                previous_cycle, previous_seconds = cycle, seconds
                timings = row.get("timings") or {}
                for label, field in phase_fields.items():
                    if field in timings:
                        timing_samples[label].append(timings[field])
                recorded_rows += 1
            except (ValueError, KeyError, TypeError, AttributeError) as error:
                raise ValueError(f"line {line_number}: {error}") from error

    if not recorded_rows:
        raise ValueError("expected at least one recorded cycle")
    print(
        f"{path}: {recorded_rows} recorded cycles, {missing_rows} missing between rows"
    )
    # WHY: Older traces can estimate intervals from row timestamps. A timestamp
    # gap across missing rows spans multiple cycles and cannot be used.
    if not timing_samples["Actual cycle interval"]:
        timing_samples["Interval from adjacent timestamps"] = timestamp_intervals
    for label, samples in timing_samples.items():
        if not samples:
            continue
        median, p95, p99, maximum = np.percentile(samples, [50, 95, 99, 100]) * 1000
        print(
            f"  {label}: p50 {median:.3f} ms, p95 {p95:.3f} ms, "
            f"p99 {p99:.3f} ms, max {maximum:.3f} ms ({len(samples)} samples)"
        )
    if deadline_ms is not None:
        actual_intervals = timing_samples["Actual cycle interval"]
        if actual_intervals:
            overruns = sum(
                interval > deadline_ms / 1000 for interval in actual_intervals
            )
            print(
                f"  Actual intervals over {deadline_ms:g} ms: "
                f"{overruns}/{len(actual_intervals)}"
            )
        else:
            print(
                "  Deadline comparison unavailable without recorded actual intervals."
            )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(
        description="Estimate joint lag or summarize cycle timing from controller traces."
    )
    parser.add_argument(
        "traces", type=Path, nargs="+", help="Completed JSONL trace files"
    )
    parser.add_argument(
        "--timing",
        action="store_true",
        help="Summarize cycle timing from JSONL or JSONL.gz",
    )
    parser.add_argument(
        "--deadline-ms",
        type=float,
        help="Compare actual cycle intervals to this deadline",
    )
    arguments = parser.parse_args()
    if arguments.deadline_ms is not None and (
        not arguments.timing
        or not math.isfinite(arguments.deadline_ms)
        or arguments.deadline_ms <= 0
    ):
        parser.error("--deadline-ms requires --timing and a positive, finite deadline")
    if arguments.timing:
        for trace_path in arguments.traces:
            try:
                report_timing(trace_path, arguments.deadline_ms)
            except (OSError, EOFError, ValueError) as error:
                parser.error(f"{trace_path}: {error}")
        raise SystemExit(0)
    loaded = []
    for trace_path in arguments.traces:
        try:
            trace = read_trace(trace_path)
        except (OSError, ValueError, KeyError) as error:
            parser.error(f"{trace_path}: {error}")
        if len(trace["time"]) < 2:
            parser.error(f"{trace_path}: expected at least two recorded cycles")
        loaded.append(trace)
    for joint_index in range(loaded[0]["command"].shape[1]):
        report_joint(loaded, joint_index)
