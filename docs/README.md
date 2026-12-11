# Hebbian Robot-Use Agents (RUA) documentation

RUA lets an LLM observe and control SO-101 robot arms through a server and
client SDKs. Connect to an assigned arm, set up your own arm locally, or run
the MuJoCo simulator. Then use an example or SDK to build your own agent loop.

## Get started

- [Connect to an assigned arm with RUA Cloud](cloud-quickstart.md).
- [Set up a physical arm locally](getting-started.md) and run your first agent
  in the browser viewer.
- [Simulate an SO-101 with MuJoCo](simulation.md) and run the Python example
  without a physical robot.
- [Install from source](install-from-source.md): prerequisites and supported
  platforms for the current checkout.
- [Windows with WSL2](windows-wsl.md): RUA requirements and USB setup considerations.
- [SO-101 calibration tool](so101-calibration.md): identify, calibrate and save
  each arm with live 3D feedback.
- [Use an existing LeRobot calibration](hardware.md): configure an explicit
  profile with your arm's calibration ID.

The [RUA setup skill](../.agents/skills/rua-setup/SKILL.md) helps a coding agent
choose the right setup path. Use the [CLI guide](../cli/README.md) for
terminal access and the [CLI skill](../.agents/skills/rua-cli/SKILL.md) for
coding-agent assistance with those commands.

## Build an agent

Start with an example agent. The SDK supplies observations and robot tools.
The server compiles jobs, reserves the arms for each run and reports
what happened for the model’s next turn.

- [Run the Python agent](../examples/python/README.md#run-an-agent) with OpenAI,
  Anthropic or Gemini, or use the [TypeScript agent](../examples/typescript/agent/README.md).

- [Write your own loop](write-your-own-loop.md): use the client with your own
  input, planner or model.
- Client libraries: [Python](../hebbian_rua/client/README.md),
  [TypeScript](../typescript-client/README.md), and [Rust](../sdk/README.md).
  Connect to a server and use its typed API and model tools.
- [Model output](model-output.md): defaults, raw results and custom presentation.
- [Examples](../examples/README.md): runnable client, agent and simulator examples.
- [RUA SDK skill](../.agents/skills/rua-sdk/SKILL.md) for coding-agent help
  with the language guides and API behavior.

## Add capabilities

- [Connect cameras](cameras.md): use USB or phone cameras
  with LiveKit and run multiple servers.
- [Record telemetry and camera video](recording.md) to MCAP and play it back in
  the browser viewer.
- [Connect a different simulator](simulators.md) to the RUA server.

## Understand and maintain RUA

- [Control model](control-model.md): job ownership, outcomes, job compilation,
  artifact export/import and explicit continuation.
- [Architecture](architecture.md): execution flow, components and dependency boundaries.
- [Motor controller](controller.md): the control loop, trajectories, safety
  guards, cycle traces and learned control.
- [ESP32-S3 controller firmware](../firmware/esp32/README.md) for a remote SO-101 arm.
- [Server reference](reference.md): commands, settings and operating behavior.
- [Standalone SO-101 setup package](https://github.com/Hebbian-Robotics/so101/tree/main/setup): calibration
  engine, browser UI, native setup format and its RUA adapter boundary.
- [Runtime invariants](control-invariants.md): motion admission, geometry guards and failure handling.
- [Contributing](../CONTRIBUTING.md): contributor workflow, validation and style.
- [Development reference](development.md) covers test selection, setup and generated contracts.
- [Release preparation](releasing.md): distribution and checks before publishing.
