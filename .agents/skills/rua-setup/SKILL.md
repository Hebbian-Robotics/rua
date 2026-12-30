---
name: rua-setup
description: Connect to an assigned robot in RUA Cloud or set up a self-managed SO-101. Verify arm feedback and open the viewer or prepare the CLI for operation.
---

# Set up a physical arm with RUA

## Choose the setup

- **Assigned in RUA Cloud.** Follow the [cloud quickstart](https://github.com/Hebbian-Robotics/rua/blob/main/docs/cloud-quickstart.md#connect-with-the-cli).
  A saved sign-in can be reused. `rua state --robot ROBOT_ID` can check a
  newly selected robot. If several robots match, ask which one to use.
- **Self-managed SO-101.** Follow [Get started with an SO-101](https://github.com/Hebbian-Robotics/rua/blob/main/docs/getting-started.md)
  to select the calibration, install RUA, and start the server. Run the printed
  `controller --connection-file` command separately on the robot host. `rua state`
  can check feedback from the configured server. For a Hebbian-managed calibration,
  check the [shared SO-101 registry](https://github.com/Hebbian-Robotics/so101-arm-configs).
