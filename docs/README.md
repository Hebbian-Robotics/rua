# Hebbian Robot-Use Agents (RUA) documentation

## Get started

- **Assigned arm** — [Sign in to Hebbian RUA Cloud](cloud-quickstart.md) and connect with the CLI or viewer.
- **Your own arm** — [Set up an SO-101 locally](getting-started.md) and run your first agent.
- **Other robots** — [Browse supported robots and examples](../robots/README.md) or [add your own](../robots/README.md#adding-a-model).
- **No hardware** — [Run the MuJoCo simulation](simulation.md) and try the Python client.

Use the [CLI guide](../cli/README.md) for terminal access. Coding agents can
use the [setup](../.agents/skills/rua-setup/SKILL.md),
[CLI](../.agents/skills/rua-cli/SKILL.md) and [SDK](../.agents/skills/rua-sdk/SKILL.md) skills.

## Build an agent

- [Choose a robot in a workspace](write-your-own-loop.md#choose-a-robot-in-a-workspace)
  and check its readiness, control groups and capabilities.
- [Run the Python agent](../examples/python/README.md#run-an-agent) with OpenAI,
  Anthropic or Gemini, or use the [TypeScript agent](../examples/typescript/agent/README.md).
- [Write your own loop](write-your-own-loop.md) with the [Python](../hebbian_rua/client/README.md),
  [TypeScript](../typescript-client/README.md) or [Rust](../sdk/README.md) SDK.
- [Connect an MCP app](mcp.md) (experimental) to your robots.
- [Choose what the model sees](model-output.md) or supply your own output formatter.
- [Browse all examples](../examples/README.md).

## Set up and operate an SO-101

- [Install from source](install-from-source.md) on Linux or macOS. For Windows, see [WSL2 and USB setup](windows-wsl.md).
- [Calibrate a new arm](so101-calibration.md) or [use an existing LeRobot calibration](so101-hardware.md#use-an-existing-lerobot-calibration).
- [Connect to a robot](sessions.md) to share a session and its recording with others.
- [Use manual controls](so101-manual-control.md#controls), [recover from a fault](so101-manual-control.md#recovering-from-a-fault) or [troubleshoot tracking](so101-manual-control.md#troubleshooting-physical-tracking).

## Add a robot or sensor

- [Choose a profile, simulator or hardware driver](../robots/README.md#adding-a-model) and [configure control groups](controller-configuration.md).
- [Connect USB or phone cameras](cameras.md) with LiveKit.
- [Record and play back a session](recording.md) or [export history across robots](recording.md#export-history-across-robots).
- [Connect a different simulator](simulators.md) or [try a LIBERO Panda](../examples/libero/README.md).
- [Read live joint feedback](external-observation.md) from a separately installed sensor driver.

## Understand and maintain RUA

| Guide | What it covers |
| --- | --- |
| [Control model](control-model.md) | Job ownership, command outcomes, compilation and continuation |
| [Server reference](reference.md) | Server settings, SDK recovery and durable job history |
| [Runtime invariants](control-invariants.md) | Motion admission, geometry guards and failure handling |
| [Motor controller](controller.md) | [Remote setup](controller.md#enrolling-a-remote-so-101), trajectories, [cycle traces](controller.md#the-cycle-trace) and learned control |
| [ESP32-S3 firmware](../firmware/esp32/README.md) | Running a remote SO-101 controller |
| [Standalone SO-101 setup](https://github.com/Hebbian-Robotics/so101/tree/main/setup) | Calibration engine, browser UI and setup files |
| [Architecture](architecture.md) | Execution flow, components and dependency boundaries |
| [Contributing](../CONTRIBUTING.md) | Workflow, validation and code style |
| [Development reference](development.md) | Test selection, generated contracts and dependencies |
| [Release preparation](releasing.md) | Distribution and publishing checks |
