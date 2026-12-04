---
name: rua-setup
description: Set up a physical SO-101 arm with RUA, cameras, and the browser viewer or coding-agent CLI. Use when a user wants help getting a real arm running with RUA.
---

# Set up a physical arm with RUA

Help the user get a physical SO-101 running with a matching published RUA
station and checkout. Default to the browser viewer; use the coding-agent CLI
or another supported example if requested. Use the checkout's
`docs/getting-started.md`, `docs/so101-calibration.md`, `docs/cameras.md`, and
`docs/recording.md` for release-specific details. The station host must be macOS
or Ubuntu; on Windows follow `docs/windows-wsl.md` and verify USB access in
Ubuntu. Ask the user to connect hardware and enter credentials privately.

Run installation, builds, discovery, and read-only checks yourself. Preserve
existing checkouts, configuration, calibration, and `.env` files. Leave
physical calibration and powered operation to the user; do not enable torque
or move the arm during setup. Support the arm, check clearance, supervise
motion, and keep the physical power cutoff accessible.

## Prepare a matching release

Check that `git`, `uv`, and `uvx` are available. Install missing prerequisites
using their official instructions. Use a complete RUA checkout for the viewer
and examples. If there is already a checkout, verify its remote and preserve its
changes; use a separate checkout if switching versions would affect work. If
not, clone `https://github.com/Hebbian-Robotics/rua.git`.

Use the example commit and published station version listed under **Check out
the examples** in `docs/getting-started.md` on the default branch. Check out
that commit in a clean checkout and set `rua_version` to the documented package
version. Verify the wheel with `uvx --from "hebbian-rua==$rua_version" rua serve --help`. If the
commit or wheel is unavailable, use a published wheel and a checkout whose
example manifests and lockfiles pin that version. Use the same wheel version
for station and CLI commands.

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

## Prepare and start the station

Ask which camera and recording features the user wants. For LiveKit, follow
`docs/cameras.md`: install the LiveKit CLI and have the user authenticate or
provide the documented environment variables privately. Use the user's chosen
project. If LiveKit is unavailable or not wanted, explain the local camera
fallback and its limitations, including unavailable remote phone cameras and
recording. Install and verify FFmpeg when recording is wanted; otherwise use
the documented recording option for the selected release.

For the viewer, check Node.js and pnpm against `.nvmrc` and the `packageManager`
field, then run `pnpm install --frozen-lockfile` and `pnpm build` in the matching
checkout. For the coding-agent path, verify
`uvx --from "hebbian-rua==$rua_version" hebbian-rua --help`. Use the CLI skill
from the matching checkout at `.agents/skills/rua-cli/SKILL.md`. If that path
is absent, look for `cli/skills/rua-cli/SKILL.md` in the same checkout. Use the
installed CLI's `--help` for command syntax supported by that release.

Start `uvx --from "hebbian-rua==$rua_version" rua serve` from the checkout root,
adding `--so101-config-directory "$arm_config_directory"` for the verified
shared registry or the appropriate option for a custom registry. Use the camera
and recording options from the matching release's guides. Keep the station
running. If the wrist camera is not detected, inspect
`uvx --from "hebbian-rua==$rua_version" rua camera-devices` and configure the
reported device as documented.

## Verify and hand off

Run `uvx --from "hebbian-rua==$rua_version" rua status --camera wrist`, using
the configured camera name if different. Allow for startup and retry briefly.
Check that the station responds, arm feedback is fresh, and the camera returns
a frame. When LiveKit is configured, also verify it reports connected and video
published; a successful exit alone does not establish publication. Diagnose
and rerun failed checks. Report unavailable features separately when using the
local fallback. Fresh feedback does not verify calibration or clearance.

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
