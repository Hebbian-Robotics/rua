---
name: rua-sdk
description: Build or troubleshoot applications using the public Hebbian RUA SDKs for Python, TypeScript, or Rust. Use for programmatic server access, observations, motion, recordings, and model tool loops.
---

# RUA SDK

## Connect and verify the target

1. Use the application's language. Check the installed SDK and server
   versions and use the matching API examples in the
   [Python](https://github.com/Hebbian-Robotics/rua/blob/main/hebbian_rua/client/README.md),
   [TypeScript](https://github.com/Hebbian-Robotics/rua/blob/main/typescript-client/README.md),
   or [Rust](https://github.com/Hebbian-Robotics/rua/blob/main/sdk/README.md)
   guide.
2. Start with the application's configured endpoint and authentication. To
   configure RUA Cloud, get the selected controller URL and bearer
   credentials from the [cloud quickstart](https://github.com/Hebbian-Robotics/rua/blob/main/docs/cloud-quickstart.md#run-a-terminal-agent).
   If the target is unclear, [inspect the workspace](https://github.com/Hebbian-Robotics/rua/blob/main/docs/write-your-own-loop.md#choose-a-robot-in-a-workspace)
   and confirm which robot to use. Use [simulation](https://github.com/Hebbian-Robotics/rua/blob/main/docs/simulation.md)
   for work that can be verified without physical hardware.
3. Open one SDK client for the selected controller and share it across that
   controller's arms. Make a read-only state call and confirm the expected
   arm names and current feedback before testing motion.

## Read, act, and verify

Read current state or an observation before choosing the next action. When
motion depends on that feedback, pass the observed arm revision. Let the
server enforce joint limits, interlocks, revision checks, and
[modeled geometry guards](https://github.com/Hebbian-Robotics/rua/blob/main/docs/control-invariants.md#geometry-guards).
Keep task-specific constraints in the application and check physical
clearance for hazards outside the model.

Inspect the server's outcome after a command. After a refusal or incomplete
move, read fresh feedback before deciding whether to retry. Use the
[control model](https://github.com/Hebbian-Robotics/rua/blob/main/docs/control-model.md)
when you need job ownership or outcome details, and the
[SDK recovery reference](https://github.com/Hebbian-Robotics/rua/blob/main/docs/reference.md#sdk-recovery-behavior)
when implementing cancellation or reconnect handling.

For an agent loop, follow [Write your own loop](https://github.com/Hebbian-Robotics/rua/blob/main/docs/write-your-own-loop.md)
for SDK tool calls and model handoff. For media setup or capture, use the
[camera](https://github.com/Hebbian-Robotics/rua/blob/main/docs/cameras.md) or
[recording](https://github.com/Hebbian-Robotics/rua/blob/main/docs/recording.md)
guide.
