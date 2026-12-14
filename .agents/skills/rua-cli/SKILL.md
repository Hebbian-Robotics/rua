---
name: rua-cli
description: Operate robots with the rua CLI. Use to inspect arm state and cameras, preview poses, run jobs, or stop motion. For workspace and robot discovery or connection, start with the quickstart.
---

# RUA CLI

## Manage and connect

Use the [RUA Cloud quickstart](https://github.com/Hebbian-Robotics/rua/blob/main/docs/cloud-quickstart.md#connect-with-the-cli)
for sign-in, workspace and arm discovery, and a read-only connection check.
Reuse the saved session and ask which robot to use if several match.
For a self-managed robot, use the
[server connection instructions](https://github.com/Hebbian-Robotics/rua/blob/main/cli/README.md#connection-and-input-conventions).

## Operate the selected robot

Keep the same workspace and robot or server URL on each command. Start with
`rua state` and use the arm names it reports. Use `rua describe` to check
geometry, coordinate frames, and cameras.

- Use `rua observation` and inspect the saved camera image when the next
  action depends on the scene or when checking the result of a move.
- Use `rua preview-pose` to compare candidate endpoints without moving.
- Use `rua job run` for ordered motion. Put arms that move together in the
  same step and use separate steps when an arm needs to settle.
- Use `rua stop ARM` to interrupt motion and hold position.

After a refusal, limited goal, or incomplete move, check the result and
current feedback before sending another command. Report an unverified
outcome as unknown.

See the [CLI operation guide](https://github.com/Hebbian-Robotics/rua/blob/main/docs/operate-with-cli.md)
for command examples and motion outcomes.
