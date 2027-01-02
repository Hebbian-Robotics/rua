# TypeScript reference agent

Run an example robot-use agent built with the
[TypeScript SDK](../../../typescript-client/README.md). Give it a task and
the LLM uses robot observations and tools to decide what to do.
The example supports Anthropic, OpenAI and Gemini. It uses the workspace
TypeScript SDK and expects a server built from the same checkout.

## Example scope

The terminal command takes one task per invocation. A task can span multiple
model turns as the agent calls tools and incorporates observations. Interactive
follow-up prompts, in-flight steering, and memory across invocations are
outside the example's scope.

## Run the agent

For an assigned arm, follow the [Hebbian RUA Cloud Quickstart](../../../docs/cloud-quickstart.md)
and use its [terminal agent connection steps](../../../docs/cloud-quickstart.md#run-a-terminal-agent). For local development, start
a [server from this checkout](../../../docs/install-from-source.md#start-the-server)
with a real arm whenever available. Reserve [MuJoCo simulation](../../../docs/simulation.md) for
testing without hardware. Use the Node.js version in the repository's `.nvmrc`
and the pnpm version in `package.json`.

Set `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, or `GEMINI_API_KEY` in the environment
or `.env`. [Enable the arm in Agent mode](../../../docs/getting-started.md#enable-the-arm-in-agent-mode).
Confirm that the arm is holding before starting. From the repository root:

```sh
pnpm install --frozen-lockfile
pnpm --filter @hebbian/agent start --provider openai \
  -- "Describe the robot state. Keep the arm still."
```

The model ends the run by calling `finish`. Press Ctrl+C to stop a CLI run.

OpenAI defaults to GPT-6.3 Astra. Pass `--model` to select another model.
Reasoning effort defaults to High. On GPT-6.3 Astra, pass
`--reasoning-effort persistent` or select
**Persistent** under **Run options** in the viewer. The agent
polls OpenAI in background mode and includes OpenAI’s clock tool on each turn.
The deadline is 24 hours and includes time spent waiting on robot tools.

For a Chat Completions server, such as Ollama, vLLM or OpenRouter, pass
`--provider openai_chat --model ID` and set `OPENAI_BASE_URL` to the server.
The model needs tool calling, and image input to see the cameras. Reasoning
effort and inference mode are not sent to these servers. The viewer does not
list this provider, since its models depend on the server.

With `openai_chat`, reviewing `last_job_run` keeps the latest live camera
view alongside the job images. The next live view replaces both, while the
initial observation stays in the conversation.

Use `--camera wrist,overhead` to select views. The model receives available
frames and the names of missing feeds on each observation. Losing a feed
does not stop a running job.

Run `pnpm --filter @hebbian/agent start --help` for arm, server, provider,
model, camera, and recording options.

The agent connects to the robot for the length of the task. If it starts the
[session](../../../docs/sessions.md), the session is recorded. Pass `--no-record` to
opt out.

For Hebbian RUA Cloud, follow the [terminal agent connection steps](../../../docs/cloud-quickstart.md#run-a-terminal-agent)
to set `RUA_API_URL` and `RUA_ROBOT` (or pass `--api-url` and `--robot`) and
export a fresh `RUA_API_TOKEN` from `rua auth token`. The example uses that token
for the run. For another authenticated API, use its HTTPS URL and the
credential supplied by its administrator.

The example uses OpenTelemetry for model and tool spans. It sends span updates
to the server as work starts and finishes. The viewer shows them live, and
server recording saves them for playback.

The Anthropic SDK adds metadata-only request spans under Claude model turns.

The agent also saves task history to the RUA server. It records provider
response IDs, model inputs and outputs, available reasoning summaries, and
tool results. Jobs submitted by tools carry the task and turn IDs. OpenAI and
Gemini inputs include the previous-response reference when present. Claude
inputs use the conversation and settings exposed by the thread SDK.

## Choose control groups

Use `--control-group <name>` for a single group. The agent selects the
server's sole group when you omit the name. In the viewer you can select
multiple groups. Enable each selected group and wait until it holds.

The agent reads `connection.describeRobot()` before starting the model.
It gives each group its own `run_job` actions and checks model calls against
the same choices.

- A five-joint SO-101 uses Cartesian pose goals and can preview poses.
  The agent hides raw joint angles whenever pose motion is available.
- A [one-joint turntable](../../rotary_joint/README.md) uses
  `goal: { joints_degrees: [30] }` to turn to 30°. Its tool list omits
  pose preview. Joint goals and waypoints need one absolute angle per
  joint in the order listed in the tool schema.
- A [mobile base](../../../docs/controller-configuration.md#drive-a-base-with-two-arms)
  uses `forward_mm`, `left_mm` and `yaw_degrees` in the same step as the arms.
- Only groups whose `gripper_access` is `commandable` accept
  `gripper_opening`. Selecting a read-only group stops the run before
  the first model turn, even if that group reports gripper feedback.

These choices apply independently in a mixed job. The server checks
joint limits, coordinated motion and current readiness at submission.

## Use the loop in your own code

[`runAgent`](src/run.ts) creates a client per task and closes it on exit.
The first live state read starts the shared event stream. The SDK handles
reconnections. See
[Write your own loop](../../../docs/write-your-own-loop.md) for SDK patterns or
[Model output](../../../docs/model-output.md) to customize what the model sees.

## Inspect model inputs

Open a task in **History** and expand a model turn's **Model input** to see
the request, including the images sent to the model in that turn.
