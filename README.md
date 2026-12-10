<p align="center">
  <a href="https://hebbianrobotics.com/">
    <img src="https://raw.githubusercontent.com/Hebbian-Robotics/rua/main/examples/typescript/viewer/public/hebbian-logo.svg" alt="Hebbian Robotics" width="128">
  </a>
</p>

<h1 align="center">Hebbian Robot-Use Agents (RUA)</h1>

<p align="center">An open-source toolkit for building LLM agents that observe
and control SO-101 robot arms.</p>

<p align="center">
  <a href="https://www.ycombinator.com/companies/hebbian-robotics">
    <img src="https://img.shields.io/badge/Y%20Combinator%20-S26-F26522?style=flat-square&amp;logo=ycombinator&amp;logoColor=white" alt="Y Combinator S26">
  </a>
  <a href="https://github.com/Hebbian-Robotics/rua/blob/main/LICENSE">
    <img src="https://img.shields.io/badge/license-MIT-blue?style=flat-square" alt="MIT license">
  </a>
  <a href="https://discord.gg/vacepQvjmg">
    <img src="https://img.shields.io/badge/Discord-join%20us-5865F2?style=flat-square&amp;logo=discord&amp;logoColor=white" alt="Join the Discord community">
  </a>
</p>

<p align="center">
  <a href="https://namespace.so/github-actions?utm_source=oss&amp;utm_campaign=rua">
    <img src="https://namespace.so/oss/badge.svg" alt="CI powered by Namespace, RUA's CI sponsor">
  </a>
</p>

Agents observe the robot and submit **typed jobs** to the RUA server. The
compiler checks a job and produces an **immutable compiled job**. The runtime
uses live robot feedback to check and execute each step. Every run produces
an **execution trace**.

Use the Python, TypeScript, or Rust SDK with your own model and agent loop, or
start with the examples for OpenAI, Claude, and Gemini.

## How it works

The controller uses measured arm state to carry out motion. The agent uses
observations and job outcomes to decide what to do next. For example, it can
submit a reach and gripper close as one job, then inspect the grasp before
submitting a lift. The server saves those decisions alongside the robot's
execution traces so the viewer can reconstruct the task.

See the [RUA documentation](https://github.com/Hebbian-Robotics/rua/blob/main/docs/README.md)
for setup, SDK guides and the server reference.

## Get started

| I want to | Start here |
| --- | --- |
| Connect to an arm already assigned to you | [RUA Cloud Quickstart](docs/cloud-quickstart.md) for CLI sign-in, live feedback, and the viewer |
| Set up and control your own SO-101 locally | [SO-101 quickstart](docs/getting-started.md) for calibration, manual control and running your first agent in the browser viewer |
| Try RUA without a robot | [SO-101 MuJoCo quickstart](docs/simulation.md) for running RUA with one or two simulated arms |
| Connect cameras | [LiveKit camera setup](docs/cameras.md) for USB cameras, phone cameras and JPEG snapshots |
| Record and replay a session | [MCAP recording guide](docs/recording.md) for saving robot telemetry and camera video |

For a local server, use the [example checkout that matches your installed server](docs/getting-started.md#check-out-the-examples).
For development on the current checkout,
see [Install from source](docs/install-from-source.md).

Codex discovers the RUA skills when you open this checkout as a local project.
To use the [`rua-setup` skill](.agents/skills/rua-setup/SKILL.md) from another
project, install it there:

```sh
npx skills add Hebbian-Robotics/rua --skill rua-setup
```

Then ask the agent to set up your arm with RUA. It checks the shared arm
registry and helps with local calibration when needed.

## Build an agent

| SDK | Install | Guide |
| --- | --- | --- |
| Python | `uv add hebbian-rua` | [Python SDK](hebbian_rua/client/README.md) for robot access and model adapters |
| TypeScript | `pnpm add hebbian-rua` | [TypeScript SDK](typescript-client/README.md) for browsers and Node.js |
| Rust | `cargo add hebbian-rua` | [Rust SDK](sdk/README.md) for async robot access |

For coding-agent help using these APIs in your application, use the
[`rua-sdk` skill](.agents/skills/rua-sdk/SKILL.md). To use it from another project,
install it there:

```sh
npx skills add Hebbian-Robotics/rua --skill rua-sdk
```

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

RUA compiles jobs automatically. The Robot Use Compiler checks and
translates the requested actions. The Robot Use Runtime prepares each step
against live robot state and admits it for execution. Advanced users can
[compile and inspect before running](docs/control-model.md#compile-before-running).
See [how execution works](docs/architecture.md#job-system-compiler-and-runtime).

See [write your own loop](docs/write-your-own-loop.md) for more on robot tools,
observations and execution.

## In this checkout

- Rust server and media companion
- [Reference agents](examples/typescript/agent/README.md) and [examples](examples/README.md)
- [CLIs](cli/README.md) for coding agents and shell workflows
- [Browser viewer](examples/typescript/viewer/README.md), manual controls and recording playback
- [SO-101 manual control](docs/so101-manual-control.md) and [calibration tools](docs/so101-calibration.md)

See [architecture](docs/architecture.md) for component boundaries.

## Install the RUA CLI

For a native Windows x64 client, see the [PowerShell install instructions](cli/README.md#install-and-run-the-cli).

The standalone release includes the server, controller, camera companion,
SO-101 setup tools, and robot models. It runs without Python, Node.js, or Rust
on Ubuntu 24.04 or compatible Linux (amd64 and ARM64) and macOS on Apple Silicon.
Install a release that provides standalone archives:

```sh
curl -fsSLo rua-install.sh https://raw.githubusercontent.com/Hebbian-Robotics/rua/main/scripts/install.sh
sh rua-install.sh
rua --help
```

Run `rua serve` to start a local RUA server, `rua controller` to attach a
controller, `rua client --help` for robot commands, and `rua so101 --help`
for hardware setup. Rerun the installer to update the standalone CLI.
Set `RUA_VERSION` to pin a release tag. The installer verifies the release
archive and puts the command in `~/.local/bin` by default.

For hosted access, see the [RUA Cloud Quickstart](docs/cloud-quickstart.md),
or run `rua auth login` with the hosted API origin, the
Supabase project origin, and the registered public OAuth client ID. Supply
these with `--api-url`, `--auth-url`, and `--client-id`, or set
`RUA_API_URL`, `RUA_AUTH_URL`, and `RUA_OAUTH_CLIENT_ID`. Open the browser
and approve the CLI sign-in. `rua arms list` uses your saved session to
show assigned arms. Run `rua arms controllers` to find controller IDs,
then use `rua client --server "$RUA_API_URL/v1/controllers/CONTROLLER_ID" state`.
`rua auth logout` removes the saved session from this computer.

An explicit account access token in `HEBBIAN_RUA_BEARER_TOKEN` can also be
used with an API origin supplied to `rua arms list`.

Workspace administrators can manage arm-scoped keys from the same account
session. Use the workspace ID returned by `rua arms list` and the assigned
arm ID.

```sh
rua auth keys list --workspace WORKSPACE_ID
rua auth keys create --workspace WORKSPACE_ID --arm ARM_ID --label "Automation"
rua auth keys revoke --workspace WORKSPACE_ID KEY_ID
```

Creation prints the token once. The default scope is read. Pass
`--scope control` for scripts that need to send robot commands.

## Python package

The [`hebbian-rua` wheel on PyPI](https://pypi.org/project/hebbian-rua/) includes
the Python SDK, model adapters, RUA server, media companion,
[`hebbian-rua` CLI](cli/README.md), and SO-101 profiles and geometry.
The release includes the SO-101 setup CLI. Install only the model SDK extras you need.
Prebuilt wheels support Linux x86-64 and ARM64
(glibc 2.39+) and macOS 14+ on Apple Silicon; Windows uses
[WSL2](docs/windows-wsl.md). The Python package requires CPython 3.12 or later.
Add RUA to your agent project with `uv add hebbian-rua`, or choose an extra
such as `uv add 'hebbian-rua[openai]'`.
For a CLI install managed by uv, run `uv tool install hebbian-rua`. Use
`rua update` to upgrade that install. In a uv project, run
`uv lock --upgrade-package hebbian-rua` and `uv sync` to update the dependency.
Run `uv run rua serve --help` for server options. The [hardware profile guide](docs/hardware.md)
shows how to configure a robot setup with an existing calibration.

## Robot support

See [supported robots](robots/README.md) for hardware and simulation support.
To add a model or backend, follow the [contribution layout](CONTRIBUTING.md#robot-integrations).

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

- [Join the Hebbian Robotics Discord](https://discord.gg/vacepQvjmg) to ask questions,
  share what you’re building, and discuss contributions.
- [Open a GitHub issue](https://github.com/Hebbian-Robotics/rua/issues) for reproducible
  bugs and focused feature requests.
- See the [contribution guide](CONTRIBUTING.md) for how to get involved.
- Read our [code of conduct](CODE_OF_CONDUCT.md) and use the
  [security policy](SECURITY.md) to report vulnerabilities privately.

## License

RUA is released under the [MIT License](LICENSE). Robot models and dependencies
keep their own licenses, listed in [third-party notices](THIRD_PARTY_NOTICES.md).
