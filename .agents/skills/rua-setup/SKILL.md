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
