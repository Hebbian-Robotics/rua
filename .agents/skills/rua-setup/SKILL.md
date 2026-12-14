---
name: rua-setup
description: Connect to an assigned robot in RUA Cloud or set up a self-managed SO-101. Verify arm feedback and open the viewer or prepare the CLI for operation.
---

# Set up a physical arm with RUA

## Choose the setup

- **Assigned in RUA Cloud.** Follow the [cloud quickstart](https://github.com/Hebbian-Robotics/rua/blob/main/docs/cloud-quickstart.md#connect-with-the-cli).
  Reuse the saved sign-in, find the assigned robot, and check its state with
  `rua state --robot ROBOT_ID`. Ask which robot to use if several match.
- **Self-managed SO-101.** Follow [Get started with an SO-101](https://github.com/Hebbian-Robotics/rua/blob/main/docs/getting-started.md)
  to select the calibration, install RUA, and start the server. With the CLI
  pointed at that server, run `rua state`. For a Hebbian-managed calibration,
  check the [shared SO-101 registry](https://github.com/Hebbian-Robotics/so101-arm-configs).

## Verify the setup

Check that the expected arms appear in state and report current measured
joints. If feedback is missing, check the controller connection before
attempting motion. On a local SO-101, compare the viewer's model with the
physical arm while torque is off and resolve any mismatch before enabling.

For a first demo, prefer the browser viewer unless the user asks for
another supported interface. For an assigned robot, follow the
[cloud viewer setup](https://github.com/Hebbian-Robotics/rua/blob/main/docs/cloud-quickstart.md#open-the-viewer)
and reuse the verified robot ID. For terminal operation, use the `rua-cli`
skill. If the task needs a camera, verify its feed before any action that
depends on the image. See the [camera guide](https://github.com/Hebbian-Robotics/rua/blob/main/docs/cameras.md)
when a feed needs to be set up.
