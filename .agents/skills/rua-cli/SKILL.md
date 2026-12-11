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

At session start, run `rua state` for robot context, including arm names and
current state. Use `rua describe` for geometry, frames, and cameras.

Choose the CLI equivalent of the SDK tool that fits the task:

- `run_job` → `rua job run <file|-> --purpose "…"` for pose, joint, and gripper
  steps. See the [job JSON example](https://github.com/Hebbian-Robotics/rua/blob/main/cli/README.md#timed-jobs).
- `preview_pose` → `rua preview-pose <arm>` for modeled feasibility. Match the
  intended move's orientation explicitly.
- `observe_robot` → `rua observation` for state and camera images. Pass
  `--expected-revision ARM=REVISION` to motion based on the capture.
- `stop` → `rua stop <arm>` to interrupt motion and hold.

Check the fault cause before clearing it. Inspect and support the arm before approving
recovery or removing torque.

Check physical clearance before motion, including workspace objects and other
arms. Camera image directions depend on camera pose. Check the achieved pose
after motion and confirm a grasp before depending on it.
After a timeout, use `rua debug operation <id>` or `rua job inspect <id>`
and check `rua state` before retrying. Follow the [continuation procedure](https://github.com/Hebbian-Robotics/rua/blob/main/docs/control-model.md#continue-a-finished-execution)
when resuming a compiled job.
