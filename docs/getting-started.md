# Get started with an SO-101

If you already have an assigned arm, start with the
[RUA Cloud Quickstart](cloud-quickstart.md). Follow the steps below to set up
and run your own arm locally.

Use the browser viewer to verify manual control and run your first agent.
Use a published server and build the viewer from the same release tag.
For development, follow [Install from source](install-from-source.md).

If you need to calibrate your arm, follow the [SO-101 calibration guide](so101-calibration.md).

## Before you start

- New or uncalibrated arm: calibrate it first with the [SO-101 calibration guide](so101-calibration.md).
- Reusing a LeRobot calibration: complete [step 1](#1-install-rua) as written, then in [section 2](#2-verify-manual-control) start the server with the configuration from [Use an existing LeRobot calibration](hardware.md#use-an-existing-lerobot-calibration) instead of the default `rua serve` command. Continue with the viewer and manual-control checks there.
- Clear objects and other arms from the arm's reach, and keep a physical power cutoff accessible.
- Supervise the first motions. [Section 2](#2-verify-manual-control) covers manual control before you enable the arm.

An arm already calibrated and configured for RUA can follow the steps as written.

## 1. Install RUA

Install [uv](https://docs.astral.sh/uv/getting-started/installation/), check out
the examples below, and [build the viewer](install-from-source.md#optional-viewer).
See [Windows with WSL2](windows-wsl.md) for Windows setup considerations.

### Check out the examples

Choose a tag from the [RUA releases](https://github.com/Hebbian-Robotics/rua/releases)
with a Python wheel for your platform. For example:

```sh
git clone https://github.com/Hebbian-Robotics/rua.git
cd rua
git switch --detach v0.1.12
```

Use the Node.js and pnpm versions specified by that checkout to build the
viewer. Its SDK comes from the release workspace.

## 2. Verify manual control

Support the arm before disabling it. Verify clearance from objects and other
arms, supervise the first motions, and keep a physical power cutoff accessible.

Configure LiveKit with `lk cloud auth` or set the three [LiveKit variables](cameras.md#connect-a-usb-camera). [Install FFmpeg](recording.md#install-ffmpeg) for recording, or add `--no-recording` to the command below. Then run the server from the repository root:

```sh
rua_release=$(git describe --tags --exact-match HEAD)
uvx --from "hebbian-rua==${rua_release#v}" rua serve
```

Start the viewer in a second terminal with `pnpm start:viewer`. Manual control needs no model key.
Wait for `measured_joints` to populate in [server state](http://127.0.0.1:8792/state).
The API can respond before arm feedback arrives. With torque off, open the
[viewer](http://127.0.0.1:8793/viewer/) and
[check that its 3D view matches the arm](so101-manual-control.md#set-up-each-so-101).
Choose **Manual**, then select **Enable arm** to hold its current pose and
acquire manual control.
Select **Use current position** to preview a goal, and use **Move to goal**
only after checking the preview and physical clearance.
See [viewer controls](so101-manual-control.md#controls) for details and
[fault recovery](so101-manual-control.md#recovering-from-a-fault) if needed.

## 3. Run your first agent

Choose a provider in Agent Run. If it needs a key, open **Settings**, save the key in this browser, and return to the workspace. You can also supply the key in the viewer environment or `.env`.

### Enable the arm in Agent mode

If the arm is enabled in **Manual**, follow the
[disable procedure](so101-manual-control.md#controls) and wait for the arm to
show **disabled**. The viewer releases the manual lease when the last enabled
arm is disabled.

Under **Control mode**, select **Agent**, then select **Enable arm** and wait
for the arm to show **holding**. Enabling in Agent mode leaves the lease
available for the program that runs the task.

### Start a task in the viewer

1. In **Run a task**, choose your provider and model. If you set up cameras,
   confirm their live feeds and select the views to share under **Run options**.
2. With the arm enabled and holding, enter “Describe what you can observe. Keep
   the arm and gripper still.” Select **Send** and check the reply. The
   agent can move the arm, so supervise the run and keep **Stop run** and the
   physical power cutoff accessible.

Use **Attach image** to send one JPEG, PNG, or WebP reference with the prompt.
The viewer shows a thumbnail before the run and saves the filename in the run
record. Select **Remove image** to clear the attachment.

## Next steps

- Use the [TypeScript reference agent](../examples/typescript/agent/README.md)
  from the same checkout, or follow the [Python examples](../examples/python/README.md)
  with the server release pinned in their manifest.
- [Write your own loop](write-your-own-loop.md) using the SDK.
- [Record a session](recording.md).
- Browse the [examples](../examples/README.md) and [documentation index](README.md).
