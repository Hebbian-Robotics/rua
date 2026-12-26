---
name: rua-cli
description: Operate robots with the rua CLI. Use to inspect arm state and cameras, preview poses, run jobs, or stop motion. Use also to find and verify the robot for a task.
---

# RUA CLI

## Manage and connect

When you need to sign in or find a robot, use the [RUA Cloud quickstart](https://github.com/Hebbian-Robotics/rua/blob/main/docs/cloud-quickstart.md#connect-with-the-cli)
to find the robot ID. Reuse the saved session and ask which robot to use if
several match.

## Operate the selected robot

`rua state --robot ROBOT_ID` can verify the selected cloud robot and show its
arm names and current feedback. `rua describe --robot ROBOT_ID` provides
geometry, frames, and camera names. Use the commands that answer what you
need for the task. Current feedback from the selected robot can often serve
several steps of a task.

### Add a browser camera

For a phone, tablet or laptop webcam, run
`rua camera invite overhead --robot ROBOT_ID --raw` once, replacing `overhead`
with a unique camera name. The label is the exact feed name.
Give the user the private `url` or display `qr_code_image` locally for scanning.
For manual setup use `server_url` and `token` when present. Keep credentials
out of shared logs and third-party QR services.
See [camera setup](https://github.com/Hebbian-Robotics/rua/blob/main/docs/cameras.md#add-a-phone).

Ask the user to open the link and select **Start streaming**. Check
`rua camera list --robot ROBOT_ID` for the returned `camera_name`, then capture
an observation with that name and verify framing before relying on the view.

### Connect before moving

Run `rua connect --robot ROBOT_ID` before `rua enable` or `rua job run`. Every
shell and agent on this computer shares that connection, so connect once per
task and check `rua session status` if a command asks you to connect. Reads,
`stop` and `disable` work without it. When the whole task is done, run
`rua disable CONTROL_GROUP` for the arms you enabled, then `rua disconnect`. Sub-agents
leave disconnecting to the agent that connected. Sessions are recorded. If
recording is unavailable, ask before using `--no-record`.

`rua disable CONTROL_GROUP` returns the arm home before turning off its motors. Use
`--immediately` only when someone is supporting the arm, because it falls.

See [sessions](https://github.com/Hebbian-Robotics/rua/blob/main/docs/sessions.md)
for shared connections, separate connections and earlier sessions.

### Choose a command

- Run `rua observation --robot ROBOT_ID --camera CAMERA --output observations`
  when the next action depends on the scene or when verifying a visible
  outcome. Open the saved JPEG and interpret image directions using the camera pose.
- Run `rua preview-pose poses.json --robot ROBOT_ID` to compare independent
  endpoints without moving. Pass a `control_group` and a `poses` array. If you omit
  orientation, the solver chooses it.
- Run `rua job run steps.json --robot ROBOT_ID --purpose "Inspect the part"`.
  Put arms that move together in the same step. Use separate steps when an
  arm must settle before the next action. Waypoints are intermediate poses
  along a move. A waypoint's `gripper_opening` starts at that crossing. A
  separate gripper step can wait for the jaw before the next move. Contact
  can stop the jaw without establishing a secure grasp.
- Run `rua stop CONTROL_GROUP --robot ROBOT_ID` to interrupt motion and hold position.

Use `rua <command> --help` or `rua <command> <subcommand> --help` for flags
and units. See the [timed job example](https://github.com/Hebbian-Robotics/rua/blob/main/cli/README.md#timed-jobs)
for the job file format.

### Interpret motion results

A refusal, incomplete move, or limited goal ends the job. Earlier steps may
already have run.

- A refusal means the command was rejected.
- A move with `goal_status` set to `limited` reached an adjusted target.
  When present, `pose_limited.advice` describes the shortfall, where the arm
  went, and a reachable alternative.
- A `stopped_short` move settled outside tolerance. The completion detail
  shows the remaining error.

The result and latest observation can help you decide whether to revise the
target, continue from the achieved state, or finish. If you finish with an
unverified outcome, you can report it as unknown.
