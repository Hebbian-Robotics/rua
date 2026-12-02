# RUA Python SDK

Use the RUA Python SDK to read robot state and camera observations, send
commands and execute action sequences on a running station. Install it with
`uv add hebbian-rua`.
Import `RobotTools` and `StationClient` from `hebbian_rua`; use
`OpenAIRobotTools`, `AnthropicRobotTools` or `GeminiRobotTools` from the matching
`hebbian_rua.client.llm.openai`, `.anthropic` or `.gemini` module with your model SDK.
Start with the [read-only state check](../../examples/python/README.md#read-your-arms-state)
or run one of the [agent examples](../../examples/python/README.md#run-an-agent).
`StationClient()` uses `HEBBIAN_STATION_URL` or `http://127.0.0.1:8792` for
station requests, including observations. Set `media_server` or
`HEBBIAN_MEDIA_SERVER` to use the media companion directly for individual camera
requests. The SDK fetches
[sequence image history](../../docs/model-output.md#images-during-action-sequences)
from the station by execution ID. The examples use the default model view.
Use the [motion unit converters](../../docs/write-your-own-loop.md#choose-motion-units-in-the-sdk)
to prepare direct SDK requests in your preferred units.

The Python package contains a PyO3 extension for CPython 3.12 and later.
Published wheels include the Rust client. Source installs build it with maturin.
A lease context awaits release on exit. The lease object exposes its status and
operations. Use `Lease.send` and `Lease.cancel_operation` when you need a
caller-assigned operation ID. Use `StationClient.wait_for_command` with a
returned command ID to observe its outcome. Use `execution = await lease.start_sequence_execution(source)`
to obtain a handle bound to the accepting station. Use `await execution.wait()` for
completion or `await execution.cancel()` to stop the sequence. A station restart
invalidates the handle and its follow-up requests return HTTP 409.
HTTP failures surface as `hebbian_rua.HttpError` with the status and response
body in `status` and `body`.

Use [the control model](../../docs/control-model.md) for a custom control
program, or [model output](../../docs/model-output.md) to change presentation
while keeping the existing loop.

Custom integrations can use `RobotToolCall`, `RobotToolResult`, `RobotToolSpec`
and `RobotObservation` from `hebbian_rua` directly. The core SDK does not import
or require a model provider.

Advanced clients can compile action sequences before acquiring control with
`StationClient.compile_action_sequence(source)`, inspect retained artifacts with
`inspect_compilation(id)`, and submit them with `Lease.start_compiled_execution(id)`.
The returned `SequenceExecution` handle binds follow-up requests to the admitting
station instance. Call `await execution.wait()` for the terminal result.
Compilation returns a `ProgramCompiled` or `ProgramRejected` value.
Save the inspection artifact's JSON for export and load it with
`import_compilation(artifact)`, which recompiles its source. An optional
`continuation=ProgramContinuation(...)` selects a prior execution's unattempted
suffix explicitly. See the
[compile-before-running example](../../docs/control-model.md#compile-before-running)
for diagnostics, artifact lifetime and execution semantics.
