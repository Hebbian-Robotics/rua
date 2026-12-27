<p align="center">
  <a href="https://hebbianrobotics.com/">
    <img src="https://raw.githubusercontent.com/Hebbian-Robotics/rua/main/examples/typescript/viewer/public/hebbian-logo.svg" alt="Hebbian Robotics" width="128">
  </a>
</p>

<h1 align="center">Hebbian Robot-Use Agents (RUA)</h1>

<p align="center">An open-source toolkit for building LLM agents that observe
and control robots through typed jobs.</p>

<p align="center">
  <a href="https://www.ycombinator.com/companies/hebbian-robotics">
    <img src="https://img.shields.io/badge/Y%20Combinator%20-S26-F26522?style=flat-square&amp;logo=ycombinator&amp;logoColor=white" alt="Y Combinator S26">
  </a>
  <a href="https://github.com/Hebbian-Robotics/rua/blob/main/LICENSE">
    <img src="https://img.shields.io/badge/license-MIT-blue?style=flat-square" alt="MIT license">
  </a>
  <a href="https://discord.gg/26w9uAkyMp">
    <img src="https://img.shields.io/badge/Discord-join%20us-5865F2?style=flat-square&amp;logo=discord&amp;logoColor=white" alt="Join the Discord community">
  </a>
</p>

<p align="center">
  <a href="https://namespace.so/github-actions?utm_source=oss&amp;utm_campaign=rua">
    <img src="https://namespace.so/oss/badge.svg" alt="CI powered by Namespace, RUA's CI sponsor">
  </a>
</p>

Agents use RUA to discover what a robot can do, request actions through
**typed jobs**, and check what happened using camera images and robot feedback.

Use the Python, TypeScript, or Rust SDK with your own model and agent loop, or
start with the examples for OpenAI, Claude, and Gemini.

| [▶ Sort faulty nuts][sorting] | [▶ Unscrew a centrifuge tube cap][wetlab] |
| :---: | :---: |
| [![SO-101 arm over a pile of nuts beside a basket](docs/images/manufacturing-demo.webp)][sorting] | [![SO-101 gripper above a rack of blue-capped tubes](docs/images/wetlab-demo.webp)][wetlab] |

[sorting]: https://hebbianrobotics.com/videos/manufacturing-demo.mp4
[wetlab]: https://hebbianrobotics.com/videos/wetlab-demo.mp4

[Get started](#get-started) · [Supported robots and examples](robots/README.md) · [How it works](#how-it-works) · [Documentation](docs/README.md)

## Get started

From your project directory, install the RUA skills for your coding agent:

```sh
npx skills add Hebbian-Robotics/rua
```

Ask your agent to start with [`rua-setup`](.agents/skills/rua-setup/SKILL.md)
to connect to an assigned arm or set up your own SO-101. Codex already
discovers the skills when you open this checkout.

| I want to | Start here |
| --- | --- |
| Connect to an arm already assigned to you | [Hebbian RUA Cloud Quickstart](docs/cloud-quickstart.md) for CLI sign-in, live feedback, and the viewer |
| Set up and control your own SO-101 locally | [SO-101 quickstart](docs/getting-started.md) for calibration, manual control and running your first agent in the browser viewer |
| Try RUA without a robot | [SO-101 MuJoCo quickstart](docs/simulation.md) for running RUA with one or two simulated arms |
| Add a robot or simulator | [Choose a working example](robots/README.md) and adapt its profile or driver in your own repository |
| Connect cameras | [LiveKit camera setup](docs/cameras.md) for USB cameras, phone cameras and JPEG snapshots |
| Connect to a robot | [Session guide](docs/sessions.md) for sharing control and a recording |
| Record and replay a session | [MCAP recording guide](docs/recording.md) for saving robot telemetry and camera video |

Public packages provide the client SDKs and CLI. To host an arm, [build the server, controller and media companion from source](docs/install-from-source.md).

## Install the RUA CLI

On Linux (amd64 or ARM64) and Apple Silicon macOS:

```sh
curl -fsSL https://raw.githubusercontent.com/Hebbian-Robotics/rua/main/scripts/install.sh | sh
```

See the [CLI installation guide](cli/README.md#install-and-run-the-cli) for other installation methods. For an assigned arm, follow the
[Hebbian RUA Cloud Quickstart](docs/cloud-quickstart.md) to sign in and connect.

## How it works

### Design direction

We want better agents to make existing robots more capable, and new robots
to work with the agents people already use.

In that future, the **agent** interprets what it sees and chooses the next
action (System 1). It also plans the task and revises the plan when something
goes wrong (System 2).

**Robot developers** implement the real-time control that carries out each
action (System 0). One arm might use inverse kinematics to reach a target.
Another might use a learned controller.

**RUA** provides the common interface. A developer should be able to expose
a robot's capabilities once, across agent frameworks. An agent could then
use the same tools to give either arm a target and check where its gripper
actually ended up.

### Example: Sorting defective nuts

[![Watch the sorting demo. The agent chooses an action, RUA checks and coordinates the job, and the controller moves the arm. Camera images and job outcomes return to the agent.](docs/images/rua-control.svg)][sorting-demo]

[sorting-demo]: https://hebbianrobotics.com/videos/nut-sorting-16x.mp4

In the demo, the agent spots a defective nut and submits a job to
reach for it and close the gripper. The compiler checks the job and produces
an **immutable compiled job**. The runtime checks each step against live
feedback before the controller moves the arm.

The controller reports how far the gripper closed. The agent can use that
measurement and a fresh camera image to decide whether to lift or try again.
The viewer combines the agent's decisions with the **execution trace** to
replay the task.

## Build an agent

| SDK | Install | Guide |
| --- | --- | --- |
| Python | `uv add hebbian-rua` | [Python SDK](hebbian_rua/client/README.md) for robot access and model adapters |
| TypeScript | `pnpm add hebbian-rua` | [TypeScript SDK](typescript-client/README.md) for browsers and Node.js |
| Rust | `cargo add hebbian-rua` | [Rust SDK](sdk/README.md) for async robot access |

Use the [`rua-sdk` skill](.agents/skills/rua-sdk/SKILL.md) for coding-agent help
with these APIs. It comes with the [RUA skills](#get-started).

The [Python agent example](examples/python/agent_quickstart.py) runs this model turn.

```python
from hebbian_rua.client.llm.openai import OpenAIRobotTools

robot_tools = OpenAIRobotTools(robot)
observation = await robot_tools.observe(wait_for_recovery=True)
response = await client.responses.create(
    model=model,
    instructions=instructions,
    tools=robot_tools.tools,
    input=[{"role": "user", "content": "Wave hello"}, observation.message],
    context_management=[{"type": "compaction"}],
    store=True,
)
turn = await robot_tools.execute(
    response, expected_revisions=observation.revisions, include_model_output=False
)
```

The next turn sends `turn.messages` and a fresh observation with
`previous_response_id=response.id` and the same compaction setting. OpenAI
automatically compacts the conversation as it grows. The
[Python examples](examples/python/README.md) cover setup and continuous loops
for OpenAI, Claude and Gemini.
Choose what reaches the model with [output formatters](docs/model-output.md).

RUA compiles jobs automatically. You can also
[inspect a compiled job before running it](docs/control-model.md#compile-before-running).
See [how execution works](docs/architecture.md#job-system-compiler-and-runtime)
or [write your own loop](docs/write-your-own-loop.md).

## In this checkout

- Rust server and media companion
- [Reference agents](examples/typescript/agent/README.md) and [examples](examples/README.md)
- [CLIs](cli/README.md) for coding agents and shell workflows
- [Browser viewer](examples/typescript/viewer/README.md), manual controls and recording playback
- [SO-101 manual control](docs/so101-manual-control.md) and [calibration tools](docs/so101-calibration.md)

See [architecture](docs/architecture.md) for component boundaries.

## Python package

See the [Python SDK installation guide](hebbian_rua/client/README.md#install)
for supported platforms, installation and updates.

## Robot support

The [robot catalog](robots/README.md) lists supported hardware, simulator integrations and driver examples.
For a complete integration in its own repository, see the [SO-101 adapter and profiles](https://github.com/Hebbian-Robotics/so101/tree/main/rua).

The API can move a real arm. Run it on a trusted network, verify clearance,
supervise initial motions and keep a physical power cutoff accessible. Support
the arm before disabling it. Follow the [hardware operating guide](docs/so101-manual-control.md).

## Research and related projects

Some reading and projects around robot-use agents:

- [Robot-Use Agents](https://web.mit.edu/phillipi/www/writing/robot-use-agents.html) — Phillip Isola's overview of the idea.
- Anthropic's [robotics evaluations](https://www.anthropic.com/research/claude-plays-robotics) and [Fable 5.2 robot-use examples](https://www.anthropic.com/claude-fable-and-mythos-5-2).
- Google's [Gemini 4 Argon for Robotics](https://developers.googleblog.com/gemini-4-argon-for-robotics) — robot control with a general-purpose model.
- NVIDIA's [Astranomy](https://research.nvidia.com/labs/srl/projects/astranomy/) — studying Astra as a robot policy.
- [PEAR](https://mit-han-lab.github.io/pear-blog/) — training reasoning models for robot use with reinforcement learning in simulation.
- [ASPIRE](https://github.com/NVlabs/ASPIRE) — agentic robot skill discovery.
- [ENPIRE](https://github.com/NVlabs/ENPIRE) — robot policy improvement through physical experiments.
- [RAX](https://robot-agent-exploration.com/) — agents learning robot programs through online exploration.
- [RoboColosseum](https://robocolosseum.ai/) — real-world robot evaluation.

## Community and contributing

- [Join the Hebbian Robotics Discord](https://discord.gg/26w9uAkyMp) to ask questions,
  share what you’re building, and discuss contributions.
- [Open a GitHub issue](https://github.com/Hebbian-Robotics/rua/issues) for reproducible
  bugs and focused feature requests.
- See the [contribution guide](CONTRIBUTING.md) for how to get involved.
- Read our [code of conduct](CODE_OF_CONDUCT.md) and use the
  [security policy](SECURITY.md) to report vulnerabilities privately.

## License

RUA is released under the [MIT License](LICENSE). Robot models and dependencies
keep their own licenses, listed in [third-party notices](THIRD_PARTY_NOTICES.md).
