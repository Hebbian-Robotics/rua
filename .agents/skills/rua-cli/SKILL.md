---
name: rua-cli
description: Operate and inspect a Hebbian robot-use server with the rua CLI, including arm motion, cameras, recordings and diagnostic traces. Use for terminal-based robot tasks.
---

# RUA CLI

For an arm assigned in RUA Cloud, the
[RUA Cloud CLI quickstart](https://github.com/Hebbian-Robotics/rua/blob/main/docs/cloud-quickstart.md#connect-with-the-cli)
covers sign-in, controller discovery, and a read-only state check. For a
self-managed arm, the operator can provide the server URL.

The CLI version should match the server. See the
[CLI installation guide](https://github.com/Hebbian-Robotics/rua/blob/main/cli/README.md#install-and-run-the-cli).

`rua state` provides a starting snapshot with arm names and current state.
`rua describe` provides geometry, frames, and cameras.

## Choosing a command

- `rua preview-pose <arm>` can answer a feasibility question without
  moving. If orientation is omitted, the solver chooses it.
  `rua preview-poses` can compare independent targets. A point preview covers the endpoint only.
  Grouped moves check modeled clearance among participating arms. Camera views can help assess
  clearance from workspace objects.
- `rua move-pose` takes a world position and orientation. `rua move-joints`
  takes joint angles. `rua move-arms` can move named arms together. If one
  arm stops during a grouped move, the others stop too.
- `rua gripper <arm> <opening>` ranges from 0 (closed) to 1 (fully open).
  Contact can stop closing without establishing a secure grasp.
- `rua job run <file|-> --purpose "…"` runs [job steps](https://github.com/Hebbian-Robotics/rua/blob/main/cli/README.md#timed-jobs)
  in order. A move passes through waypoints and settles at its goal. A required stop is a goal
  in a separate step. A waypoint's `gripper_opening` starts
  at that crossing.
- `rua observation --camera <name>` can provide fresh arm feedback and a
  camera image when the next action depends on the scene or when checking
  what changed after a move. Image directions depend on camera pose.
- `rua stop <arm>` interrupts motion and holds position. `rua rehome <arm>`
  opens the gripper before returning to the pose and opening saved at enable.

`rua --help` lists commands. `rua <command> --help` and
`rua <command> <subcommand> --help` show the installed version's arguments,
flags, and defaults.

## Interpreting motion results

A refusal, incomplete move, or limited goal ends the job. Earlier steps
may already have run.

- A refusal means the command was rejected.
- A completed move with `goal_status` set to `limited` reached an adjusted
  target. When present, `pose_limited.advice` describes the shortfall,
  where the arm went, and a reachable alternative.
- A `stopped_short` move settled outside tolerance. The completion detail
  shows the remaining error. The error alone cannot tell you why it stopped.

The result and latest observation can help you decide whether to revise the
target, continue from the achieved state, or finish. If you finish with an
unverified outcome, you can report it as unknown.
