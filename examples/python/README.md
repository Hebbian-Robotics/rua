# Python examples

For an assigned robot, follow the [Hebbian RUA Cloud Quickstart](../../docs/cloud-quickstart.md)
and use its [terminal agent connection steps](../../docs/cloud-quickstart.md#run-a-terminal-agent). For your own
robot, [start a local server](../../docs/getting-started.md). Use
[simulation](../../docs/simulation.md) for testing without hardware. The examples connect to the API at `RUA_API_URL`
or the local default, and to the robot in `RUA_ROBOT` or the only robot available.
Use matching SDK and server builds. To run examples from this checkout, run commands
from the repository root with `uv run --locked python` and use paths such as
`examples/python/agent_quickstart.py`.

For a matching release, the example environment installs the Python SDK
pinned in `pyproject.toml`.

```sh
cd examples/python
uv sync --locked
```

## Read robot state

Run this check with the robot disabled.

```sh
uv run python - <<'PYTHON'
import asyncio
from hebbian_rua import RuaClient

async def main():
    async with RuaClient() as server:
        state = await server.state()
        for group in state.control_groups:
            print(group.control_group, group.mode, group.joint_names, group.measured_joints)

asyncio.run(main())
PYTHON
```

## Preview and move

[`hello_robot.py`](hello_robot.py) enables the arm, previews a target, moves,
and opens the gripper. Check the target and clearance before running on hardware.
Wait for any active job on the target arm to finish before starting.
If hardware is unavailable, use the [simulation quickstart](../../docs/simulation.md#2-run-hello_robot).

## Run an agent

Set `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, or `GEMINI_API_KEY` in the environment
or `.env`. Configure LiveKit on the server for the normal camera workflow.
[`agent_quickstart.py`](agent_quickstart.py) enables one control group and
gives the model motion tools. If the server has several groups, select one
with `--control-group NAME`. The example exits before enabling a read-only
group. Pass the provider. OpenAI defaults to GPT-6.3 Astra. Other providers
require a model ID.

```sh
uv run agent_quickstart.py --provider openai \
    --camera wrist --camera overhead \
    "Describe what you see. Keep the arm still."
```

To run a model behind a Chat Completions server, such as Ollama, vLLM or
OpenRouter, pass `--provider openai_chat` with its model ID and point the
OpenAI client at the server. The model needs tool calling, and image input
to see the cameras. Local servers usually accept any API key.

```sh
OPENAI_BASE_URL=http://localhost:11434/v1 OPENAI_API_KEY=local \
    uv run agent_quickstart.py --provider openai_chat --model qwen3-vl \
    "Describe what you see. Keep the arm still."
```

Add `--persistent-reasoning` to opt in on GPT-6.3 Astra. The example polls
OpenAI in background mode and includes OpenAI’s clock tool on each turn. The
deadline is 24 hours and includes time spent waiting on robot tools.

The example checks the selected group's capabilities with `describe_robot()`.
It prefers Cartesian goals when available and uses the group's
[supported actions](../../docs/control-model.md#jobs) to build the tool
schema and validate calls.

Run `uv run agent_quickstart.py --help` for control group, camera, server, and model
options. See [Write your own loop](../../docs/write-your-own-loop.md) and
[Model output](../../docs/model-output.md) when adapting the example.

For Hebbian RUA Cloud, follow the [terminal agent connection steps](../../docs/cloud-quickstart.md#run-a-terminal-agent)
to set `RUA_API_URL` and `RUA_ROBOT` and export a fresh
`RUA_API_TOKEN` from `rua auth token`. The example passes the
exported token to the SDK for the run. For another authenticated API,
use its HTTPS URL and the credential supplied by its administrator.

The agent continues each run using OpenAI Responses, Claude Message Threads,
or Gemini Interactions. Each provider holds the conversation history. Subsequent
turns send the new tool results and observations. The Claude SDK can replay
the conversation to restore an expired or interrupted thread.

The model can use `task_progress` to keep track of the task. It takes a plan,
notes, or both, and each replaces the previous value. A call with neither field
reads the current plan and notes back. The latest call stays in the conversation,
so the example does not repeat the plan and notes in observations.

Progress, preview-only, and sequence-history turns can reuse the last live
observation. The agent refreshes it after motion or a stale observation. If the
server refuses a command because of a stale revision or interlock, the agent
waits for a fresh observation before continuing. A fault or uncertain command
outcome ends the run.

With `openai_chat`, reviewing `last_job_run` keeps the latest live camera
view alongside the job images. The next live view replaces both, while the
initial observation stays in the conversation.

## Example scope

- The robot state snippet reads a single snapshot. Continuous monitoring and
  robot control are outside its scope.
- `hello_robot.py` previews and executes a scripted move. Camera-based target
  selection and model-driven decisions are outside its scope.
- `agent_quickstart.py` accepts one task per invocation. Model tool turns,
  plans, and notes are scoped to that run. Interactive follow-up prompts,
  in-flight steering, and memory between invocations are outside its scope.

## Watch live cameras

Follow the [camera setup](../../docs/cameras.md#connect-a-usb-camera) to add
named cameras to the server. Repeat `--camera NAME` for each view. The agent
receives available frames and the names of missing feeds on each observation.
Use `uv run rua camera list` from this directory to find
the server's camera names. Run a server of the version this example pins.

To add a remote phone camera, configure LiveKit on the server and create an
invite from **Workspace → Camera setup → Remote camera** in the viewer, or run
`cargo run --locked -p hebbian-rua --bin rua -- camera invite overhead`
from the checkout root on the server host. Open the invite
on the camera device and start streaming. Pass `--camera overhead` to the
Python example. Use a server from the same checkout as the invite command.
See [Add a phone](../../docs/cameras.md#add-a-phone) for setup details.

Follow [watch a USB camera](../../docs/cameras.md#watch-a-usb-camera)
to view the feeds while the agent runs. The camera guide also covers
[options when LiveKit Cloud is unavailable](../../docs/cameras.md#when-livekit-cloud-is-unavailable).

## Inspect a run in Jaeger

[Start Jaeger](https://www.jaegertracing.io/docs/2.23/getting-started/) with the
OTLP HTTP receiver, then run the agent with the trace endpoint:

```sh
OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=http://127.0.0.1:4318/v1/traces \
  uv run agent_quickstart.py --provider openai \
    "Describe the robot state. Keep the arm still."
```

Open [Jaeger](http://127.0.0.1:16686/) and look up the trace ID printed by the
agent, or search for the `hebbian-python-agent` service. Completed model and
tool spans appear as they are exported, so refresh during a longer run. The
top-level run span appears when the run ends. Traces include timing, model and
tool names, and error status. Prompts, images, and tool arguments stay out of
the spans.

Claude request spans come from the Anthropic SDK in metadata-only mode.

The quickstart also sends task history to the RUA server. That history
includes model inputs and responses, provider tool-call IDs, and tool
results. Jobs carry the task and turn IDs and inherit the active trace
context. The OpenTelemetry span exporter continues to send metadata.

## Inspect model inputs

Open **History** in the viewer and select a task. Expand a model turn's
**Model input** to inspect the request, including images submitted in that turn.
Provider continuation IDs link requests that reuse earlier messages.
