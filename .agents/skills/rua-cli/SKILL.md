---
name: rua-cli
description: Operate and inspect a Hebbian robot-use server with the hebbian-rua CLI, including arm motion, cameras, recordings and diagnostic traces. Use for terminal-based robot tasks.
---

# RUA CLI

Use `hebbian-rua` from the server's release. In a project that installs the
wheel, use `uv run hebbian-rua`. Otherwise use
`uvx hebbian-rua==<server version>`. In a source checkout, use
`cargo run --locked -p hebbian-rua --bin hebbian-rua --`.
See the [CLI guide](https://github.com/Hebbian-Robotics/rua/blob/main/cli/README.md)
at the matching release. Use the installed CLI's `--help` and
`<command> --help` for defaults, JSON formats, units, and exit codes.

Use `--server` to select the public URL for robot and camera requests.
Start with `state` to identify arms, frames, joint order, faults, interlocks,
and the current holder. Use `observation` when a decision depends on images
and check the timestamps if you need to compare frames. Pass the observed
revision for dependent motion. Use `--raw` when the compact view omits
details needed to diagnose the result.

Get operator authorization for `--take-lease` or `lease revoke`. Check the
fault cause before clearing it. Inspect and support the arm before approving
recovery or removing torque.

Before motion, check the world frame and physical clearance. Camera image
directions depend on camera pose. When comparing a pose preview with a move,
supply the same explicit orientation because their defaults differ. Preview
checks modeled feasibility. Check the workspace for objects and other arms
before relying on it.

After motion, check completion and the achieved pose. A limited target can
differ from what you requested. A gripper that stopped short may have met
contact or a blockage. Confirm a grasp from relevant observation before
depending on it. After a timeout, inspect the retained operation or job
outcome and current state before retrying. For a compiled continuation,
resume at the first unattempted step of a compatible revision.
