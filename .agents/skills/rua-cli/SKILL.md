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
[CLI installation guide](https://github.com/Hebbian-Robotics/rua/blob/main/cli/README.md#install-and-run-the-cli).

At session start, run `rua state` for robot context, including arm names and
current state. Use `rua describe` for geometry, frames, and cameras.

## CLI counterparts to the SDK's default tools

- `rua job run <file|-> --purpose "…"` runs a sequence of pose, joint, or
  gripper steps from [job JSON](https://github.com/Hebbian-Robotics/rua/blob/main/cli/README.md#timed-jobs).
- `rua preview-pose <arm>` reports the modeled result of a target pose
  without moving. If orientation is omitted, the solver chooses it.
- `rua observation` captures arm feedback, revisions, and selected camera
  images. Motion commands accept `--expected-revision ARM=REVISION` to reject
  motion if the arm revision has changed since capture.
- `rua stop <arm>` interrupts active motion and holds the arm.

`rua --help` lists other commands. `rua <command> --help` shows the installed
version's arguments, flags, and defaults, including for subcommands.

## Operating precautions

Check the fault cause before clearing it. Inspect and support the arm before approving
recovery or removing torque.

Check physical clearance before motion, including workspace objects and other
arms. Camera image directions depend on camera pose. Check the achieved pose
after motion and confirm a grasp before depending on it.
