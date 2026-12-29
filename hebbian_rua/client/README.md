# RUA Python SDK

Use the RUA Python SDK to read robot state and camera observations, send
commands and execute jobs through the RUA server.

For a server with several robots, [discover the robots in your workspace](../../docs/write-your-own-loop.md#choose-a-robot-in-a-workspace)
before connecting to a controller.

Use the [`rua-sdk` skill](../../.agents/skills/rua-sdk/SKILL.md) for
coding-agent help with this SDK. It comes with the
[RUA skills](../../README.md#get-started).

## Install

The [`hebbian-rua` wheel on PyPI](https://pypi.org/project/hebbian-rua/) includes
the Python SDK, model adapters and the [RUA CLI](../../cli/README.md).
Prebuilt wheels support Linux x86-64 and ARM64
(glibc 2.39+) and macOS 14+ on Apple Silicon; Windows uses
[WSL2](../../docs/windows-wsl.md). The Python package requires CPython 3.12 or later.
Add RUA to your agent project:

```sh
uv add hebbian-rua
```

Use `uv run rua` from that project to run the bundled CLI. For a global
uv-managed CLI, run `uv tool install hebbian-rua` and use `rua update` to upgrade it.
See the [CLI installation guide](../../cli/README.md#install-and-run-the-cli) for
other installation methods.

To install a model adapter extra, use a command such as
`uv add 'hebbian-rua[openai]'`. To update the SDK dependency in an existing
project, run `uv lock --upgrade-package hebbian-rua` and `uv sync`.

If you also host a server, see the [hardware profile guide](../../docs/so101-hardware.md)
and run `cargo run --locked -p hebbian-rua-server -- serve --help` for server options.

## Connect and read state

Import `RobotTools` and `RuaClient` from `hebbian_rua`; use
`OpenAIRobotTools`, `AnthropicRobotTools` or `GeminiRobotTools` from the matching
`hebbian_rua.client.llm.openai`, `.anthropic` or `.gemini` module with your model SDK.
For servers that speak Chat Completions but not Responses, such as Ollama, vLLM
or OpenRouter, use `OpenAIChatRobotTools` from `hebbian_rua.client.llm.openai_chat`
with the openai extra and the client's `base_url`. Chat Completions keeps no
history, so append each turn's messages to your own list and resend it.
Start with the [read-only state check](../../examples/python/README.md#read-robot-state)
or run one of the [agent examples](../../examples/python/README.md#run-an-agent).
`RuaClient()` uses the API at `RUA_API_URL`, else `http://127.0.0.1:8792`,
for every request, including camera snapshots and observations. Pass
`robot=` (or set `RUA_ROBOT`) with a robot ID, your alias for it or its
location; with exactly one robot available it is used automatically. The
robot is found on first use. `list_robots()`, `list_workspaces()`,
`list_workspace_control_groups()` and `set_robot_alias(robot_id, alias)` help you
choose one. The SDK fetches
[job image history](../../docs/model-output.md#images-during-jobs)
from the server by run ID. The examples use the default model view.
Use the [motion unit converters](../../docs/write-your-own-loop.md#choose-motion-units-in-the-sdk)
to prepare direct SDK requests in your preferred units.

For Hebbian RUA Cloud, get the API URL, robot and token from the
[Cloud Quickstart](../../docs/cloud-quickstart.md#run-a-terminal-agent).

For an authenticated API, pass its HTTPS URL and token explicitly as
`RuaClient(api_url, robot="picker", bearer_token=token)`. The token is sent
only over HTTPS or loopback HTTP, with HTTP and event-stream requests to the
API origin, including reconnects.
Authenticated requests reject redirects. A separate media origin receives
no server token.

Use `async with RuaClient() as client:` to close the client on exit.
`connect()`, live reads and telemetry subscriptions share one automatically
reconnecting stream. Passing `run_after` starts buffering replay immediately.
HTTP calls such as `await client.recording_status()` work independently.

[Connect to the robot](../../docs/sessions.md) before enabling an arm or moving:

```python
async with RuaClient() as client, client.session():
    arm = client.control_group("arm")
    await arm.enable()
    ...
    await arm.disable()  # returns home, then turns off the motors
```

The session is recorded unless you pass `record=False`. `disable` with
`immediately=True` turns off the motors where the arm is, so support it first.

The Python package contains a PyO3 extension for CPython 3.12 and later.
Published wheels include the Rust client. Source installs build it with maturin.
Motion helpers on `RuaClient.control_group(name)` submit one-step jobs and wait for their
outcomes. Use `execution = await server.start_job_execution(source, purpose="Move to the inspection pose")`
to obtain a durable job handle, or use `await arm.start_job(steps, purpose=...)`
for steps on one arm. Use `await execution.cancel()` to request a
stop and `await execution.wait()` to see the confirmed outcome. The job ID
remains available after restart.
Use `await client.inspect_execution_trace(run_id)` to read the durable trace
after reconnecting.
HTTP failures surface as `hebbian_rua.HttpError` with the status and response
body in `status` and `body`.

Use [the control model](../../docs/control-model.md) for a custom control
loop, or [model output](../../docs/model-output.md) to change presentation
while keeping the existing loop.

Custom integrations can use `RobotToolCall`, `RobotToolResult`, `RobotToolSpec`
and `RobotObservation` from `hebbian_rua` directly. The core SDK does not import
or require a model provider.

Use `async with agent_task(client, description, report_error=logger.warning) as task`
for a provider loop. Register its `RobotTools` instance with
`task.robot_tools(tools)` and set `task.outcome` and `task.detail` when the loop
finishes. The SDK records task history and requests cancellation of those jobs
if the enclosing Python task is cancelled. Call `await task.cancel_jobs()`
when the loop chooses to stop its jobs and needs the cancellation result.
A connection loss leaves
server-owned jobs running. Tool results expose a typed `job_run` or `refusal`
when available and indicate whether the motion outcome is uncertain.

Advanced clients can compile jobs before acquiring control with
`RuaClient.compile_job(source)`, inspect retained artifacts with
`inspect_compiled_job(id)`, and submit them with `RuaClient.start_compiled_job_execution(id, purpose="Move to the inspection pose")`.
Call `await execution.wait()` on the returned handle for the terminal result.
Compilation returns a `JobCompiled` or `JobCompilationRejected` value.
Save the inspection artifact's JSON for export and load it with
`import_compiled_job(artifact)`, which recompiles its source. An optional
`prior_job_run_id` links the new run to a finished execution. See the
[compile-before-running example](../../docs/control-model.md#compile-before-running)
for diagnostics, artifact lifetime and execution semantics.
