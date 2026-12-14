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

Start with `rua state --robot ROBOT_ID` to verify the selected cloud robot and
read its current feedback. Keep that ID throughout the task and use the arm
names it reports. Check `rua <command> --help` or
`rua <command> <subcommand> --help` for syntax in the installed version.
Inspect a fresh camera image when the next action depends on the scene or
when verifying a visible outcome.

After a refusal, limited goal, or incomplete move, check the result and
current feedback before deciding whether to revise the target or continue
from the achieved state. Report an unverified outcome as unknown.

For a worked example or help interpreting a result, see the
[CLI operation guide](https://github.com/Hebbian-Robotics/rua/blob/main/docs/operate-with-cli.md).
