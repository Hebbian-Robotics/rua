---
name: rua-cli
description: Operate and inspect a Hebbian robot-use server with the rua CLI, including arm motion, cameras, recordings and diagnostic traces. Use for terminal-based robot tasks.
---

# RUA CLI

For an arm assigned in RUA Cloud, the
[RUA Cloud CLI quickstart](https://github.com/Hebbian-Robotics/rua/blob/main/docs/cloud-quickstart.md#connect-with-the-cli)
covers sign-in, controller discovery, and a read-only state check. For a
self-managed arm, the operator can provide the server URL.

Reuse an existing session. If sign-in is required, have the user complete
[remote sign-in](https://github.com/Hebbian-Robotics/rua/blob/main/docs/cloud-quickstart.md#sign-in-from-a-remote-machine)
in the terminal. Keep callback URLs and tokens out of chat and logs.
Choose the requested workspace and robot before interpreting arm names.
When several robots match, ask which to use.

The CLI version should match the server. See the
[CLI installation guide](https://github.com/Hebbian-Robotics/rua/blob/main/cli/README.md#install-and-run-the-cli).

`rua state` provides a starting snapshot with arm names and current state.
`rua describe` provides geometry, frames, and cameras.

## Choosing a command

- `rua preview-pose <file|->` takes an `arm` and a `poses` array with one
  or more independent candidates. It checks endpoint feasibility without moving.
  If orientation is omitted, the solver chooses it. Compare candidates in one call.
  See `rua preview-pose --help` for the JSON format and unit options.
- `rua job run <file|-> --purpose "…"` runs [job steps](https://github.com/Hebbian-Robotics/rua/blob/main/cli/README.md#timed-jobs)
  in order. Use one step for arms that move together, and separate steps for
  goals where an arm must settle. Waypoints are intermediate poses along a
  move. A waypoint's `gripper_opening` starts at that crossing. A separate
  gripper step can wait for the jaw before the next move. Contact can stop the
  jaw without establishing a secure grasp.
- `rua observation --camera <name>` can provide fresh arm feedback and a
  camera image when the next action depends on the scene or when checking what
  changed after a move. Open the saved JPEG in the agent harness to inspect
  it. Image directions depend on camera pose.
- `rua stop <arm>` interrupts motion and holds position.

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
