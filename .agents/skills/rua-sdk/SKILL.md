---
name: rua-sdk
description: Build or troubleshoot applications that use the public Hebbian RUA SDKs for Python, TypeScript, or Rust. Use for programmatic server access, observations, motion, recordings, and model tool loops.
---

# RUA SDK

For an arm assigned in RUA Cloud, start with the
[RUA Cloud Quickstart](https://github.com/Hebbian-Robotics/rua/blob/main/docs/cloud-quickstart.md#run-a-terminal-agent)
to get the controller URL and bearer credentials. For a self-managed arm,
use the application's configured server URL and authentication.

For local simulation or self-hosting, use the [source setup guide](https://github.com/Hebbian-Robotics/rua/blob/main/docs/install-from-source.md) to build the runtime.

Use the application's language. Check its installed SDK and server versions,
then select the matching release of the guide and examples.

- [Python](https://github.com/Hebbian-Robotics/rua/blob/main/hebbian_rua/client/README.md)
- [TypeScript](https://github.com/Hebbian-Robotics/rua/blob/main/typescript-client/README.md)
- [Rust](https://github.com/Hebbian-Robotics/rua/blob/main/sdk/README.md)

Start with a read-only state call and validate changes in
[simulation](https://github.com/Hebbian-Robotics/rua/blob/main/docs/simulation.md).

Rely on server-side joint limits, interlocks, revision checks, and
[modeled geometry guards](https://github.com/Hebbian-Robotics/rua/blob/main/docs/control-invariants.md#geometry-guards)
in place of duplicate client checks. Pass the observed revision for dependent
motion and handle server refusals and outcomes. Keep task-specific constraints
in the application and verify physical clearance for hazards outside the model.

Follow the [control model](https://github.com/Hebbian-Robotics/rua/blob/main/docs/control-model.md) for job ownership
and the [SDK recovery reference](https://github.com/Hebbian-Robotics/rua/blob/main/docs/reference.md#sdk-recovery-behavior)
for cancellation and reconnects.

Follow [Write your own loop](https://github.com/Hebbian-Robotics/rua/blob/main/docs/write-your-own-loop.md)
for observations, tool execution, and model handoff. For media, use the
[camera](https://github.com/Hebbian-Robotics/rua/blob/main/docs/cameras.md) and
[recording](https://github.com/Hebbian-Robotics/rua/blob/main/docs/recording.md) guides.
