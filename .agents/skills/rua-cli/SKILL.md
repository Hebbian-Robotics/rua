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

## Choosing a command

- Use `rua preview-pose <arm>` to answer a feasibility question without
  moving. Omit orientation to let the solver choose it. Use `rua preview-poses`
  to compare independent targets. A point preview covers the endpoint only.
  Grouped moves check modeled clearance among participating arms. Assess
  clearance from workspace objects using the scene.
- Use `rua move-pose` for a world position and orientation, `rua move-joints`
  for joint angles, or `rua move-arms` to move named arms together. If one
  arm stops during a grouped move, the others stop too.
- `rua gripper <arm> <opening>` ranges from 0 (closed) to 1 (fully open).
  Contact can stop closing without establishing a secure grasp.
- `rua job run <file|-> --purpose "…"` runs [job steps](https://github.com/Hebbian-Robotics/rua/blob/main/cli/README.md#timed-jobs)
  in order. A move passes through waypoints and settles at its goal. Use a
  separate step for a required stop. A waypoint's `gripper_opening` starts
  at that crossing.
- Use `rua observation --camera <name>` for fresh arm feedback and a camera
  image when the next action depends on the scene or you need to see what
  changed after a move. Interpret image directions using the camera pose.
- `rua stop <arm>` interrupts motion and holds position. `rua rehome <arm>`
  opens the gripper before returning to the pose and opening saved at enable.

Use `rua --help` to discover commands and `rua <command> --help` for the
installed version's arguments, flags, and defaults. For nested commands,
use `rua <command> <subcommand> --help`.

## Interpreting motion results

A refusal, incomplete move, or limited goal ends the job. Earlier steps
may already have run.

- A refusal means the command was rejected.
- A completed move with `goal_status` set to `limited` reached an adjusted
  target. When present, `pose_limited.advice` describes the shortfall,
  where the arm went, and a reachable alternative.
- A `stopped_short` move settled outside tolerance. The completion detail
  shows the remaining error. The error alone cannot tell you why it stopped.

Use the result and the latest observation to decide whether to revise the
target, continue from the achieved state, or finish. Report the outcome to
the user and say when it could not be verified.
