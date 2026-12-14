# Operate a robot with the RUA CLI

Start with the robot you verified in the [CLI connection guide](cloud-quickstart.md#connect-with-the-cli).
Pass the verified robot ID as `--robot ROBOT_ID` on each cloud command.

## Inspect the robot

- Run `rua state --robot ROBOT_ID` for arm names, measured state, faults, and interlocks.
- Run `rua describe --robot ROBOT_ID` for geometry, coordinate frames, and cameras.
- Run `rua observation --robot ROBOT_ID --camera CAMERA --output observations` when the next
  action depends on the scene or when checking what changed after a move.
  Open the saved JPEG and interpret image directions using the camera pose.

## Preview and run motion

- Use [pose previews](../cli/README.md#pose-previews) to compare independent
  endpoints for one arm without moving. Run
  `rua preview-pose poses.json --robot ROBOT_ID`. If you omit orientation, the solver
  chooses it.
- Use [timed jobs](../cli/README.md#timed-jobs) to run ordered steps. Put arms
  that move together in the same step. Use separate steps where an arm must
  settle before the next action. Run
  `rua job run steps.json --robot ROBOT_ID --purpose "Inspect the part"`. Waypoints are intermediate poses along a
  move. A waypoint's `gripper_opening` starts at that crossing. A separate
  gripper step can wait for the jaw before the next move. Contact can stop
  the jaw without establishing a secure grasp.
- Run `rua stop ARM --robot ROBOT_ID` to interrupt motion and hold position.

Use `rua <command> --help` or `rua <command> <subcommand> --help` for the
installed version's arguments, units, and defaults.

## Interpret motion results

A refusal, incomplete move, or limited goal ends the job. Earlier steps may
already have run.

- A refusal means the command was rejected.
- A completed move with `goal_status` set to `limited` reached an adjusted
  target. When present, `pose_limited.advice` describes the shortfall, where
  the arm went, and a reachable alternative.
- A `stopped_short` move settled outside tolerance. The completion detail
  shows the remaining error.

Use the result and a fresh observation to decide whether to revise the
target, continue from the achieved state, or finish.
