---
name: rua-setup
description: Connect to an assigned arm through RUA Cloud or set up a physical SO-101 locally with RUA, cameras, and the browser viewer or coding-agent CLI.
---

# Set up a physical arm with RUA

Start with the [RUA Cloud Quickstart](https://github.com/Hebbian-Robotics/rua/blob/main/docs/cloud-quickstart.md) if
the user has an assigned arm. Follow [Getting started](https://github.com/Hebbian-Robotics/rua/blob/main/docs/getting-started.md)
for a self-managed SO-101. Build the server, controller and media companion
from that checkout. Install the released `rua` CLI on computers used to operate the arm.
Use the linked guides for calibration, cameras,
recording, and manual control. Prefer the browser viewer unless the user
requests the CLI or another supported example.

Run installation, builds, discovery, and read-only checks yourself. Use
the documentation from the selected release when setting up a local checkout.
Preserve existing checkouts, configuration, calibration, and `.env` files.
Have the user enter credentials privately.

For a Hebbian-managed calibration, check the
[shared SO-101 registry](https://github.com/Hebbian-Robotics/so101-arm-configs)
before checking the local registry. Use discovered calibration only after the
user confirms that the adapter belongs to the calibrated arm.

Leave physical calibration and powered operation to the user. Ask before
launching the calibration tool. During handoff, have the operator verify
physical clearance, confirm the arm matches the viewer, and keep the power
cutoff accessible.
