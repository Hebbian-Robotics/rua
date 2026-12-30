# Get started with an SO-101

Use the browser viewer to check your own SO-101 and run your first agent.
For an assigned arm, follow the [Hebbian RUA Cloud Quickstart](cloud-quickstart.md).

## Before you start

Clear the arm's reach, keep a physical power cutoff accessible and supervise
the first motions. If your arm is new, [calibrate it](so101-calibration.md)
with the arm supported and torque off. If you already have a RUA or LeRobot
calibration, continue to installation.

## 1. Install RUA

[Clone the repository](install-from-source.md#clone-the-repository) and
[prepare the checkout](install-from-source.md#prepare-the-checkout).
Build the [media companion](install-from-source.md#build-the-media-companion)
and [viewer](install-from-source.md#build-the-viewer) from that same checkout.
On Windows, follow the [WSL2 setup](windows-wsl.md).

## 2. Verify manual control

Choose the startup instructions for your calibration. For a first check
without LiveKit or FFmpeg, use the [local snapshots option](install-from-source.md#choose-camera-and-recording-options).

- **RUA setup** — [Start the server](install-from-source.md#start-the-server) with automatic arm discovery.
- **LeRobot** — [Create a profile and start the server with it](so101-hardware.md#use-an-existing-lerobot-calibration).

1. From the checkout root in a separate terminal, run `pnpm start:viewer`.
   Manual control needs no model key.
2. Wait for `measured_joints` in
   `cargo run --locked -p hebbian-rua --bin rua -- state --raw`.
   The API can respond before feedback arrives. With torque off, open the
   [viewer](http://127.0.0.1:8793/viewer/) and
   [check that the 3D model matches the arm](so101-manual-control.md#check-the-model-before-enabling).
   Resolve any mismatch before enabling torque.
3. Verify clearance and keep the power cutoff within reach. Choose **Manual**,
   select **Connect & Enable** to hold the current pose.
4. Select **Set goal to current position** to preview a goal. Use **Move to goal**
   only after checking the preview and physical clearance.

See [viewer controls](so101-manual-control.md#controls) for details and
[fault recovery](so101-manual-control.md#recovering-from-a-fault) if needed.

## 3. Run your first agent

### Enable the arm in Agent mode

If the arm is enabled in **Manual**, clear its path home, follow the
[disable procedure](so101-manual-control.md#controls) and wait for the arm to
show **disabled**.

Under **Control mode**, select **Agent**. In **Run a task**, choose your
provider and model. If needed, add a [model API key](../examples/typescript/viewer/README.md#model-api-keys)
in **Settings**. Confirm any camera feeds and select the views to share under
**Run options**.

Check clearance, select **Connect & Enable** and wait for **holding**.

### Start a task in the viewer

The agent can move the arm. Supervise the run and keep **Stop run** and the
physical power cutoff accessible. Enter “Describe what you can observe. Keep
the arm and gripper still.” Select **Send** and check the reply.

Use **Attach image** to send one JPEG, PNG, or WebP reference with the prompt.
The viewer shows a thumbnail before the run and saves the filename in the run
record. Select **Remove image** to clear the attachment.

## Next steps

- Use the [TypeScript reference agent](../examples/typescript/agent/README.md)
  from the same checkout, or follow the [Python examples](../examples/python/README.md)
  with the server release pinned in their manifest.
- [Write your own loop](write-your-own-loop.md) using the SDK.
- [Share a session](sessions.md) and [record it](recording.md).
- Browse the [examples](../examples/README.md) and [documentation index](README.md).
