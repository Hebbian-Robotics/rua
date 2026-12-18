# Choose what the model sees

The SDK separates the full server payload from the concise text and camera
images sent to the model. Start with the
[Python agent example](../examples/python/README.md#run-an-agent).

## Model views in the adapters

The concise view keeps measured arm state, command outcomes and limit details.
A `limited` result can mean the arm reached an endpoint adjusted by the planner.
Model views use millimetres and degrees. Direct server calls and full payloads
use metres and radians. See the
[tool input units](../schemas/robot-tool-input-units.json) for argument conversion.
Motion JSON in the [CLI](../cli/README.md) uses the same unit fields. The
CLI exposes state and camera snapshots as separate commands. The example
agent loops can attach observations to tool results and retain job
images across calls.

When preparing a continuous move fails because of stops or reversals, both
views keep the server's `stop_required_waypoint_indices` and its guidance for
[splitting and revalidating the move](control-model.md#optional-move-timing).

## Images during jobs

For model tools, `cameras` in Python and TypeScript and `with_cameras` in Rust
select views to sample when available. A missing feed leaves the other views
and arm state usable. Each observation tries the selected cameras again.
If you previously relied on camera loss to stop motion, update your
configuration before upgrading. The model can respond at its next observation,
but losing a selected feed no longer stops a running job. To require a feed
for observations and throughout motion, move its name to
`required_cameras` in Python, `requiredCameras` in TypeScript, or
`with_required_cameras` in Rust.

Model jobs sample configured cameras during motion, independently of
recording. The server timestamps retrieval. Slow or unavailable cameras
can leave gaps without delaying motion.

| Interface | Read job images |
| --- | --- |
| Model | Call `observe_robot` with `source: "last_job_run"` for labelled images from the most recently submitted job, even if replies arrived out of order. Use `source: "current"` for a fresh view. |
| SDK | Read the last retrieved history with `job_images()` in Python or Rust, or `jobImages()` in TypeScript. |
| HTTP | Include `capture_cameras` in [`POST /job-runs`](reference.md#durable-job-runs). Use the returned ID with `GET /job-runs/{id}/images`, even after reconnecting. A `null` response means pending or unavailable. |

The [server](../server-core/src/runtime/job_images.rs) keeps up to eight
histories. Completed histories expire after five minutes or on eviction.
Each response contains at most eight images and 2 MiB of JPEG data.

## Full output

Pass a different view of your existing tools to any provider adapter:

```python
from hebbian_rua import full_formatter
from hebbian_rua.client.llm.openai import OpenAIRobotTools

model_tools = OpenAIRobotTools(robot.with_output_formatter(full_formatter))
```

`robot` is your existing `RobotTools` instance. `full_formatter` shows all fields
in their original units and precision. It includes configured observation
cameras, notes and camera availability/timing information.

## Your own formatter

A formatter receives full data for both observations and tool results.
Branch on `output.kind` or `output.call.name` to tailor the model view.

```python
from hebbian_rua import (
    ModelContent,
    RobotOutput,
    render_output,
    select_output_cameras,
    summarize_output,
)
from hebbian_rua.client.llm.openai import OpenAIRobotTools


def format_for_task(output: RobotOutput) -> ModelContent:
    output = summarize_output(output)
    output = select_output_cameras(output, {"wrist"})
    return render_output(output)


model_tools = OpenAIRobotTools(robot.with_output_formatter(format_for_task))
```

### Compose transforms before rendering

Summarize or select fields before rendering converts units. A formatter can
change the model's text and image selection. The configured capture, camera
requirements and job execution belong to the underlying tools.
A formatter error reaches the caller after execution without retrying the
command.

## Application data and logging

Log `result.data` or `observation.data` when you need full server payloads.
Use `text` and `cameras` to inspect the model-facing view.
In Python, `capture()` includes the original camera capture metadata.

## TypeScript and Rust

TypeScript offers `withOutputFormatter`, `fullFormatter`, `summarizeOutput`,
`selectOutputCameras`, and `renderOutput`. See the
[output helpers](../typescript-client/src/output-format.ts).

Rust applications assemble provider messages. Use `result.data()` for raw
outcomes, `result.model_data()` for the concise view, and the
[formatting helpers](../contracts/src/model_view.rs) for custom presentation.

## Reference: fields and unit conversion

See the shared [field-selection fixture](../tests/fixtures/model-concise.json)
and [unit-conversion fixture](../tests/fixtures/model-response.json) for exact
output. The formatter implementations live in
[Python](../hebbian_rua/client/llm/response_format.py),
[TypeScript](../typescript-client/src/response-format.ts), and
[Rust](../contracts/src/model_view.rs).
