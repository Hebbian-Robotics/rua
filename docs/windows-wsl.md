# Windows with WSL2

For client commands from PowerShell, use the
[native Windows x64 client](../cli/README.md#native-windows-client).

On an x86-64 Windows PC, build the server from source inside Ubuntu 24.04 under WSL2. Follow the [local setup guide](getting-started.md). Native
Windows server operation and USB hardware operation under WSL are not validated.

For a USB arm, follow [Microsoft's WSL USB guide](https://learn.microsoft.com/en-us/windows/wsl/connect-usb).
Installing usbipd and sharing a device require administrator access on Windows;
attaching it does not. Attach again after unplugging or restarting WSL, or use
usbipd's auto-attach functionality. An attached device is unavailable to Windows.

- Choose [camera and recording options](install-from-source.md#choose-camera-and-recording-options)
  inside Ubuntu.
- Confirm the arm appears inside Ubuntu and your user can access its serial port.
  USB forwarding does not install missing kernel drivers or grant device permissions.
- Run the [SO-101 calibration tool](so101-calibration.md) inside Ubuntu. With an
  [explicit profile](hardware.md#use-an-existing-lerobot-calibration), use the serial path visible inside WSL,
  preferably `/dev/serial/by-id/`. Check each arm's identity after reconnecting.
- For cameras, see [LiveKit Cameras](https://github.com/Hebbian-Robotics/livekit-cameras)
  for browser capture options and [RUA camera setup](cameras.md) for connecting
  streams to the agent. A USB camera captured inside WSL also needs forwarding
  and a compatible kernel driver; browser capture can avoid that requirement.

Keep the arm supported with torque off during setup. USB forwarding has not been
benchmarked for RUA control loops; verify timing and disconnect behavior on your
hardware before relying on it.
