---
name: rua-setup
description: Connect to an assigned arm through RUA Cloud or set up a physical SO-101 locally with RUA, cameras, and the browser viewer or coding-agent CLI.
---

# Set up a physical arm with RUA

First check whether the user has an arm assigned in RUA Cloud. If they do,
follow the [RUA Cloud Quickstart](https://github.com/Hebbian-Robotics/rua/blob/main/docs/cloud-quickstart.md)
for sign-in, arm discovery, and the viewer or CLI. Use the local setup below
for a self-managed arm.

## Set up a local SO-101

Help the user get a physical SO-101 running with a matching published RUA
server and checkout. Default to the browser viewer; use the coding-agent CLI
or another supported example if requested. Use the checkout's
`docs/getting-started.md`, `docs/so101-calibration.md`, `docs/cameras.md`, and
`docs/recording.md` for release-specific details. The server host must be macOS
or Ubuntu; on Windows follow `docs/windows-wsl.md` and verify USB access in
Ubuntu. Ask the user to connect hardware and enter credentials privately.

Run installation, builds, discovery, and read-only checks yourself. Preserve
existing checkouts, configuration, calibration, and `.env` files. Leave
physical calibration and powered operation to the user; do not enable torque
or move the arm during setup. Support the arm, check clearance, supervise
motion, and keep the physical power cutoff accessible.

## Prepare a matching release

Use the prerequisites and release pair under **Check out the examples** in
`docs/getting-started.md`. Verify an existing checkout's remote and use a
separate checkout when switching revisions would disturb existing work. Verify
that the documented wheel is available. If a pin is unavailable, choose a
published wheel and a checkout whose examples pin the same release. Use that
version for both the server and CLI.

## Find the arm configuration

Ask the user to connect the arm and wrist camera and remove the lens cap. Check
the shared Hebbian registry first: clone
`https://github.com/Hebbian-Robotics/so101-arm-configs.git` into a sibling
directory, or verify and reuse an existing checkout of that remote. Update a
clean checkout with `git pull --ff-only`; preserve local changes and do not
replace an unrelated directory. From the RUA checkout root:

```sh
arm_config_directory="$(pwd)/../so101-arm-configs"
uvx --from "hebbian-rua==$rua_version" rua so101-discover --so101-config-directory "$arm_config_directory"
```

Match the connected adapter's USB serial to an entry. Confirm with the user
that the adapter belongs to that calibrated arm, particularly if it may have
been swapped; a serial match alone does not establish physical calibration.
Use the shared directory only for a verified match. Never overwrite conflicting
or malformed local calibration to make startup succeed.

If no shared entry matches, check the user's existing local registry with
`uvx --from "hebbian-rua==$rua_version" rua so101-discover` and use a matching
configuration if appropriate. The default registry is `$XDG_CONFIG_HOME/so101-setup`
(or `~/.config/so101-setup`); respect an existing `SO101_SETUP_DIRECTORY` or
user-specified directory. If the shared registry cannot be downloaded, report
that the shared check could not be completed and check the local registry.
If no suitable calibration exists, explain that the arm needs setup and follow
`docs/so101-calibration.md`; ask before starting the calibration tool and have
the user perform the physical steps. Save their arm's configuration in their
own registry, not the shared checkout, and rerun discovery. Diagnose invalid
entries and USB failures before proceeding.

## Prepare and start the server

Follow `docs/cameras.md` and `docs/recording.md` for the user's chosen features.
For LiveKit, use the user's project and ask them to authenticate or provide
credentials privately. Report which features are available with local cameras
if LiveKit is unavailable. Install and verify FFmpeg if recording is wanted.

Build and start the selected viewer or CLI path from the matching checkout.
Start the server with the verified shared or local registry and the camera and
recording options from the release guides. Leave it running. If the wrist
camera is missing, inspect the devices with `rua camera-devices` and follow
the camera guide.

## Verify and hand off

Run `uvx --from "hebbian-rua==$rua_version" rua status --camera wrist`, using
the configured camera name if different. Allow for startup and retry briefly.
When LiveKit video is required, use `--require-livekit-video` if the selected
release lists it in `rua status --help`. For earlier releases, check that the
status reports published video. Diagnose and rerun failed checks. Report
unavailable features when using the local fallback. Verify calibration and
physical clearance during the operator handoff.

Give the user runnable commands for their chosen path. For the viewer, run
`pnpm start:viewer` from the checkout and open
`http://127.0.0.1:8793/viewer/`; have the user select a supported provider
and enter any API key locally. Point to the matching getting-started guide for
checking the physical arm against the 3D model and enabling Agent mode. Suggest
“Describe what you can observe. Keep the arm and gripper still.” as the first
task, and explain that the agent can still command motion and needs supervision.
For the CLI, point to the bundled CLI skill and the same stationary first task.

Show where to inspect activity, how to record and replay if configured, and how
to add a phone camera if LiveKit is available. Point to the examples and
`docs/write-your-own-loop.md` for building an agent with the matching SDK.
