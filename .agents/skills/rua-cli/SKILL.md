---
name: rua-cli
description: Operate and inspect a Hebbian robot-use server with the rua CLI, including arm motion, cameras, recordings and diagnostic traces. Use for terminal-based robot tasks.
---

# RUA CLI

For an arm assigned in RUA Cloud, start with the
[RUA Cloud CLI quickstart](https://github.com/Hebbian-Robotics/rua/blob/main/docs/cloud-quickstart.md#connect-with-the-cli)
for sign-in, controller discovery, and a read-only state check. For a
self-managed arm, use the server URL supplied by the operator.

Use a CLI version matching the server. Follow the
[CLI installation guide](https://github.com/Hebbian-Robotics/rua/blob/main/cli/README.md#install-and-run-the-cli)
and use the installed CLI's `rua --help` and `rua <command> --help` for command syntax,
defaults, units, and exit codes.

Start with `rua state`. Use `rua observation` when the decision depends
on images, and pass the observed revision for dependent motion. Follow the
[CLI command guide](https://github.com/Hebbian-Robotics/rua/blob/main/cli/README.md#connection-and-input-conventions) for input units
and observation options.

Check the fault cause before clearing it. Inspect and support the arm before approving
recovery or removing torque.

Before motion, check the world frame and physical clearance. Camera image
directions depend on camera pose. When comparing a pose preview with a move,
supply the same explicit orientation because their defaults differ. Preview
checks modeled feasibility. Check the workspace for objects and other arms
before relying on it.

After motion, verify the outcome and achieved pose. Confirm a grasp before
depending on it. After a timeout, use `rua debug operation <id>` or `rua job inspect <id>`
and check `rua state` before retrying. Follow the [continuation procedure](https://github.com/Hebbian-Robotics/rua/blob/main/docs/control-model.md#continue-a-finished-execution)
when resuming a compiled job.
