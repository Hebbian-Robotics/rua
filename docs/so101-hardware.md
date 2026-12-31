# SO-101 hardware

## Supported hardware

RUA supports single-arm and bimanual SO-101 setups on hardware and in
[MuJoCo](simulation.md). Both support planned IK and joint motion. In a
bimanual profile, check each `base_poses` transform against the physical mount
before motion.

### Learned policies

The `so101_pose_v1` policy requires one SO-101, an untransformed base and
50 Hz control. Install ONNX Runtime on the Unix controller host and set
`ORT_DYLIB_PATH` if needed. Set `controller = "policy"` in the profile.
Under `[policy]`, set `kind = "so101_pose_v1"` and `onnx` as in the
[policy settings](https://github.com/Hebbian-Robotics/so101/blob/main/rua/profiles/so101-policy-settings.toml).

The [SO-101 policy](https://github.com/Hebbian-Robotics/so101/tree/main/policy) checks geometry, observation and action formats. RUA checks the trained target lead limits. Test the policy before powered
operation. See [policy preview limitations](controller.md#previewing-a-policy-pose).

The ONNX model takes float inputs `goal` (1×21) and `history` (1×150) and
returns `action` (1×5). Its metadata must match the configured arm.

| Key | Meaning |
|---|---|
| `method` | `supermimic_official_so101_pose_v1`, the observation contract |
| `action_mode` | `default_pose_offset` computes target = offset + scale × action |
| `action_offset_radians`, `action_scale_radians` | Two JSON lists with an offset and positive scale for each of five joints |
| `target_lead_static_radians`, `target_lead_following_seconds`, `target_lead_max_joint_speed` | Match `static_margin_radians` and `following_lag_seconds` in `[tracking]` and `max_joint_speed` in `[policy]`. Maximum lead is the static margin plus lag times capped speed. |
| `target_lead_load_limited_radians` | Match the per-joint cap in `[effort]`, calculated as `joint_effort_limits` divided by `reported_load_percent_per_radian_of_lead`. |
| `observation_joint_offset` | JSON list of 5 joint offsets subtracted from observations |
| `hardware`, `station_urdf_sha256` | Optional binding that limits the model to one URDF |

## Use an existing LeRobot calibration

If you already calibrated your SO-101 with LeRobot, point a local RUA profile
at its calibration ID and serial port. For a new arm, follow the
[SO-101 calibration guide](so101-calibration.md).

Each physical SO-101 needs its own serial port, LeRobot calibration and verified
model mapping. The bundled profile provides starting values, not a calibration
or universal servo tune. Keep the arm supported with torque off during setup,
and keep a physical power cutoff accessible.

1. Find the robot ID you used in [LeRobot's SO-101 setup](https://huggingface.co/docs/lerobot/en/so101).
   By default, the server reads
   `~/.cache/huggingface/lerobot/calibration/robots/so_follower/<id>.json`
   using that ID. Identify the arm's serial port. Prefer a stable
   `/dev/serial/by-id/` path on Linux. On macOS, use the arm's `/dev/cu.*` device.
2. Create a private profile such as `$HOME/.config/rua/so101.toml`:

   ```toml
   extends = ["so101", "so101-soft-gripper-camera-assembly"]
   name = "my-so101"
   control_groups = ["arm"]

   [feetech]
   ports = { arm = "/dev/serial/by-id/your-arm" }
   calibration_ids = { arm = "your-calibration-id" }
   joint_signs = [1, 1, 1, 1, 1]
   joint_offsets_radians = [0.0, 0.0, 0.0, 0.0, 0.0]
   ```

   The key `arm` is the server name you will see in state and use in clients.
   Use the same name in `control_groups`, `ports` and `calibration_ids`.
   This example models the original-scale TPU gripper, camera bracket and
   HBVCAM-W20217 V22 wrist camera supplied with our setup. For the stock rigid
   gripper without that camera assembly, use `extends = "so101"`.

3. With the server stopped and torque off, apply and verify the servo gains
   using your hardware setup tools. The pinned so101 runtime defines the gains
   by joint, not the robot profile. Server startup verifies the gains
   but does not write them. Recheck them after calibration.
4. [Build the media companion](install-from-source.md#build-the-media-companion)
   and [choose camera and recording options](install-from-source.md#choose-camera-and-recording-options).
   Save `{}` as `server.json` beside `so101.toml`. Save the following
   provisioning request as `main.json` in that directory.

   ```json
   {
     "deployment": { "mode": "hardware" },
     "control_groups": {
       "arm": { "source": "profile", "profile": "so101.toml", "profile_control_group": "arm" }
     }
   }
   ```

   Start the server from the checkout root. Append your chosen options.

   ```sh
   cargo build --locked -p hebbian-rua-server -p hebbian-rua
   umask 077
   test -f "$HOME/.config/rua/operator-token" || openssl rand -hex 32 > "$HOME/.config/rua/operator-token"
   RUA_MANAGEMENT_TOKEN="$(cat "$HOME/.config/rua/operator-token")" \
   RUA_DATABASE_URL="sqlite://$HOME/.local/share/rua/so101.sqlite3" \
   target/debug/hebbian-rua-server serve --config "$HOME/.config/rua/server.json"
   ```

   On first setup, register the controller from another terminal. Later
   starts read the stored assignment from the same database.

   ```sh
   RUA_MANAGEMENT_TOKEN="$(cat "$HOME/.config/rua/operator-token")" \
   RUA_API_URL=http://127.0.0.1:8792 \
   target/debug/rua operator controllers apply main "$HOME/.config/rua/main.json"
   ```

   Run the printed [controller command](controller.md#start-a-controller-on-the-server-host)
   in another terminal and wait for feedback. Before enabling, move each joint gently with
   torque off and compare SDK measured joints and tool poses to the physical
   arm and bundled model. Verify signs, offsets, calibrated endpoints and gripper
   travel on this assembly. Check the configured model in the viewer before motion.

Profile and calibration changes take effect after a server restart. Support
and disable the arm before restarting. Calibrated endpoints define joint limits.
the URDF supplies geometry. Neither establishes physical clearance or support.
Keep profiles and calibration backups private.

Before increasing speed, [validate the hardware](so101-manual-control.md#hardware-validation)
and check clearance around objects outside the model. If the arm lags,
[check physical tracking](so101-manual-control.md#troubleshooting-physical-tracking)
and [measure following lag](controller.md#estimate-following-lag) on a completed
trace. Never relax limits to hide poor tracking.
