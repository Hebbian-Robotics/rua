---
name: rua-sdk
description: Build or troubleshoot applications using the public Hebbian RUA SDKs for Python, TypeScript, or Rust. Use for programmatic server access, observations, motion, recordings, and model tool loops.
---

# RUA SDK

## Connect and verify the target

The application's language, installed SDK, server version, and endpoint
are useful starting points. The
[Python](https://github.com/Hebbian-Robotics/rua/blob/main/hebbian_rua/client/README.md),
[TypeScript](https://github.com/Hebbian-Robotics/rua/blob/main/typescript-client/README.md),
and [Rust](https://github.com/Hebbian-Robotics/rua/blob/main/sdk/README.md)
guides have API examples for each client.

The [cloud quickstart](https://github.com/Hebbian-Robotics/rua/blob/main/docs/cloud-quickstart.md#run-a-terminal-agent)
covers the API URL, robot selection and credentials when establishing a cloud connection.
[Workspace discovery](https://github.com/Hebbian-Robotics/rua/blob/main/docs/write-your-own-loop.md#choose-a-robot-in-a-workspace)
can help identify an unclear target. [Simulation](https://github.com/Hebbian-Robotics/rua/blob/main/docs/simulation.md)
works for tasks that can be verified without physical hardware.

A read-only state call verifies the names and feedback in `state.control_groups`.
Select a target with `client.control_group(name)` in Python or
`client.controlGroup(name)` in TypeScript. The name can still be `arm`.
Control groups on the same robot can share an SDK client.

Enabling a control group and running jobs need a
[session](https://github.com/Hebbian-Robotics/rua/blob/main/docs/sessions.md).
Connect for the length of the task, disable the groups you enabled, then
disconnect. Disabling returns the group home unless `immediately` is set.

## Use feedback and outcomes

A state read or observation can help when the next action depends on the
robot's current position or scene. Pass the observed revision when motion
depends on that feedback. The server enforces joint limits, interlocks, and
[modeled geometry guards](https://github.com/Hebbian-Robotics/rua/blob/main/docs/control-invariants.md#geometry-guards).
Applications can set task-specific constraints and account for physical
hazards outside the model.

After a refusal or incomplete move, the outcome and latest feedback can
help decide whether a retry makes sense. Use the
[control model](https://github.com/Hebbian-Robotics/rua/blob/main/docs/control-model.md)
when you need job ownership or outcome details, and the
[SDK recovery reference](https://github.com/Hebbian-Robotics/rua/blob/main/docs/reference.md#sdk-recovery-behavior)
when implementing cancellation or reconnect handling.

For an agent loop, follow [Write your own loop](https://github.com/Hebbian-Robotics/rua/blob/main/docs/write-your-own-loop.md)
for SDK tool calls and model handoff. For media setup or capture, use the
[camera](https://github.com/Hebbian-Robotics/rua/blob/main/docs/cameras.md) or
[recording](https://github.com/Hebbian-Robotics/rua/blob/main/docs/recording.md)
guide.
