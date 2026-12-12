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

For an assigned arm, follow the [RUA Cloud Quickstart](../../../docs/cloud-quickstart.md)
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
The CLI and viewer default to Persistent reasoning on GPT-6.3 Astra and High on
other models. Override the default with `--reasoning-effort` or under **Run options**
in the viewer. In Persistent mode the agent polls OpenAI in background mode and
includes the hosted clock on each turn.
The deadline is 24 hours and includes time spent waiting on robot tools.

Run `pnpm --filter @hebbian/agent start --help` for arm, server, provider,
model, camera, and recording options.

Pass `--record` to request recording for this task. The server finalizes
the recording when the task ends. If a manual recording is already running,
it stays under manual control. See [recording](../../../docs/recording.md#start-a-recording).

For RUA Cloud, follow the [terminal agent connection steps](../../../docs/cloud-quickstart.md#run-a-terminal-agent)
to set `HEBBIAN_RUA_SERVER_URL` to your controller URL and export a fresh
`HEBBIAN_RUA_BEARER_TOKEN` from `rua auth token`. The example uses that token
for the run. For another authenticated gateway, use its HTTPS URL and the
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

## Use the loop in your own code

[`runAgent`](src/run.ts) creates a client per task and closes it on exit.
The first live state read starts the shared event stream. The SDK handles
reconnections. See
[Write your own loop](../../../docs/write-your-own-loop.md) for SDK patterns or
[Model output](../../../docs/model-output.md) to customize what the model sees.

## Inspect model inputs

Open a task in **History** and expand a model turn's **Model input** to see
the request, including the images sent to the model in that turn.
