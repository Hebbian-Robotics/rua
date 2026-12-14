---
name: rua-cli
description: Operate robots with the rua CLI. Use to inspect arm state and cameras, preview poses, run jobs, or stop motion. For workspace and robot discovery or connection, start with the quickstart.
---

# RUA CLI

## Manage and connect

Use the [RUA Cloud quickstart](https://github.com/Hebbian-Robotics/rua/blob/main/docs/cloud-quickstart.md#connect-with-the-cli)
for sign-in, workspace and arm discovery, and a read-only connection check.
Reuse the saved session and ask which robot to use if several match.

## Operate the selected robot

Follow the [CLI operation guide](https://github.com/Hebbian-Robotics/rua/blob/main/docs/operate-with-cli.md)
and keep the verified robot ID for the task. Use the arm names reported by
that robot and start from current feedback. Inspect a fresh camera image
when the next action depends on the scene or when verifying a visible outcome.

After a refusal, limited goal, or incomplete move, check the result and
current feedback before deciding whether to revise the target or continue
from the achieved state. Report an unverified outcome as unknown.
