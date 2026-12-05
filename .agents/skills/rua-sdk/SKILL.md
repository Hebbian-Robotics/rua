---
name: rua-sdk
description: Build or troubleshoot applications that use the public Hebbian RUA SDKs for Python, TypeScript, or Rust. Use for programmatic server access, observations, motion, recordings, and model tool loops.
---

# RUA SDK

Use the application's language and check its installed SDK and server versions.
Read the corresponding guide and examples from the matching release or checkout.
The links below point to the current repository. If the skill was installed on
its own, follow those links or open the same paths at the project's release tag.

| Language | Public SDK guide | Starting point |
| --- | --- | --- |
| Python | [Python SDK](https://github.com/Hebbian-Robotics/rua/blob/main/hebbian_rua/client/README.md) | [Read arm state](https://github.com/Hebbian-Robotics/rua/blob/main/examples/python/README.md#read-your-arms-state) |
| TypeScript | [TypeScript SDK](https://github.com/Hebbian-Robotics/rua/blob/main/typescript-client/README.md) | [Read robot state](https://github.com/Hebbian-Robotics/rua/blob/main/typescript-client/README.md#read-robot-state) |
| Rust | [Rust SDK](https://github.com/Hebbian-Robotics/rua/blob/main/sdk/README.md) | Connect with `RuaClient::connect` and read `station.state()` using the lifecycle in the guide. |

## Build against a running server

- Start with a read-only state call against the application's server. The local
  default is `http://127.0.0.1:8792`. Discover arm and camera names from the
  server configuration and state before choosing targets or views.
- For direct motion, use the SDK's lease lifecycle and release the lease when
  done. Check enable and motion outcomes before issuing dependent commands.
  Use pose previews to check feasibility and distinguish targets reached from
  limited or stopped motion. Direct SDK requests use metres and radians on
  the wire. Use the [SDK unit converters](https://github.com/Hebbian-Robotics/rua/blob/main/docs/write-your-own-loop.md#choose-motion-units-in-the-sdk)
  for inputs in millimetres or degrees.
- For jobs, keep the execution handle, inspect its terminal result,
  and use the SDK's explicit cancel operation when the application needs to
  stop motion. A timeout waiting for the result leaves the outcome uncertain.
  Reconcile it before attempting another move. See the
  [control model](https://github.com/Hebbian-Robotics/rua/blob/main/docs/control-model.md)
  and [SDK recovery behavior](https://github.com/Hebbian-Robotics/rua/blob/main/docs/reference.md#sdk-recovery-behavior).

## Adapt a maintained example

- **Scripted motion.** Use [Python's preview-and-move example](https://github.com/Hebbian-Robotics/rua/blob/main/examples/python/hello_robot.py)
  for lease ownership and outcome checks. Adapt the arm, target, and clearance
  to the user's server. Use the [MuJoCo quickstart](https://github.com/Hebbian-Robotics/rua/blob/main/docs/simulation.md)
  for a test run without hardware.
- **Camera observations or recordings.** Use the language guide for the public
  methods and consult the [camera guide](https://github.com/Hebbian-Robotics/rua/blob/main/docs/cameras.md)
  or [recording guide](https://github.com/Hebbian-Robotics/rua/blob/main/docs/recording.md)
  for server prerequisites and artifact behavior.
- **Model tool loop.** Start with [Write your own loop](https://github.com/Hebbian-Robotics/rua/blob/main/docs/write-your-own-loop.md)
  and the [Python](https://github.com/Hebbian-Robotics/rua/blob/main/examples/python/README.md#run-an-agent)
  or [TypeScript](https://github.com/Hebbian-Robotics/rua/blob/main/examples/typescript/agent/README.md)
  reference agent. The application owns model calls and termination. Refresh
  observations after motion and pass observation revisions to tool execution
  where supported.
