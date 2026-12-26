# Upgrade saved data to control groups

Use this procedure when moving from the server with compilation schema 7
to schema 8. Upgrade the server, controllers, simulators and clients together.
Live requests use `control_group` and `control_groups`. A group can still be
named `arm` or `arms`.

## Update live clients

Use the new names in the same deployment. The live API has no aliases
for the old selectors. Keep configured names and the keys in revision maps
unchanged. For example, a step targeting `arm` now has a `control_groups`
map with the single key `arm`.

| Surface | Earlier spelling | Current spelling |
| --- | --- | --- |
| Commands and observations | `arm`, `arms` | `control_group`, `control_groups` |
| Gripper in robot capabilities | `has_gripper` | `gripper_access` is `null`, `observation_only` or `commandable`. Offer commands only for `commandable`. |
| Recorded synchronized move | `group_id` | `synchronized_move_id` |
| Profile binding | `profile_arm` | `profile_control_group` |
| CLI | `rua arms list`, `--arm` | `rua control-groups list`, `--control-group` |
| Workspace assignment | `rua workspaces assign-arm`, `arm_id` | `rua workspaces assign-control-group`, `control_group_id` |
| Workspace route | `/v1/workspaces/{workspace_id}/arms` | `/v1/workspaces/{workspace_id}/control-groups` |
| Python | `client.arm(name)` | `client.control_group(name)` |
| TypeScript | `client.arm(name)`, `{ arm: name }` | `client.controlGroup(name)`, `{ controlGroup: name }` in SDK options. JSON fields stay in snake case. |
| Rust | `ArmCommand`, `ArmState` | `ControlGroupCommand`, `ControlGroupState` |
| MCP | `power_on_arm`, `power_off_arm`, `stop_arm` | `power_on_control_group`, `power_off_control_group`, `stop_control_group` |

Check each group's `supports_joint_moves` and `supports_pose_moves` before
offering motion. A joint-only profile has no tool frame and reports
`controller: "joints"`. Its jaw axis can be null.

For state and observations, read `joint_names`, `max_joint_speed`,
`surface_guard`, `jaw_closing_axis` and `description` from each
[control group](reference.md#read-joint-feedback). The old top-level
`robot` field named the profile. Each group now reports `profile`.
In `GET /robot`, read `profile` and `description` from each entry in
`control_groups`. The robot ID from discovery remains the selector for the entire robot.

The controller's `--group` still selects controller membership.
MCAP topic paths use the configured name. The viewer can read previous
`/server/state` records directly. Leave the original recordings intact.

## Take an offline backup

1. Finish jobs and recordings, [end sessions](sessions.md#how-a-session-ends),
   support and disable physical devices, then stop all writers, including
   remote workers. Keep clients disconnected until verification is complete.
2. Preserve a private, restorable copy of the whole deployment. Include
   configuration, custom profiles and assets, registry and calibration,
   workspace and account databases, recordings and each history database
   **with any SQLite sidecars**. Keep the old binaries with the backup.
3. [Prepare the new checkout](install-from-source.md#prepare-the-checkout).
   Run the commands below at its root with access to the backup. Use the
   updated built-in profiles from this checkout. Convert custom profiles,
   including any inherited fragments, separately.

This procedure assumes the [controller store](controller-configuration.md)
already holds the controller records. Resolve older inline `server.json`
layouts or [parked configurations](controller-configuration.md#upgrade-saved-controller-configurations)
before this upgrade.

## Check and convert copies

The example assumes a backup under `$HOME/rua-upgrade/before`. Substitute the
actual paths and omit inputs you do not have. Repeat `history` for each
controller's storage ID, which defaults to the controller name. Point it
at the database itself. The usual location under the recordings directory
is `api-groups/recordings/<storage_id>/history.sqlite3`.

```sh
before="$HOME/rua-upgrade/before"
after="$HOME/rua-upgrade/after"
history="recordings/api-groups/recordings/main/history.sqlite3"
uv run rua-dev migrate-control-groups configuration "$before/configuration"
uv run rua-dev migrate-control-groups profile "$before/profiles"
uv run rua-dev migrate-control-groups history "$before/$history"
uv run rua-dev migrate-control-groups job "$before/job.json"
```

The default dry run performs the conversion in a temporary directory and
discards it. Allow room for a copy and SQLite's transaction journal. Inspect
the counts and resolve errors on a working copy. The command refuses
symlinks, duplicate JSON keys and conflicting old and new selectors.

Supply `--output` to publish a new file or directory after conversion. Use
fresh paths outside the input directories. Existing destinations and stale
SQLite sidecars at the destination block publication.

```sh
umask 077
mkdir -p "$after/recordings/api-groups/recordings/main"
uv run rua-dev migrate-control-groups configuration "$before/configuration" --output "$after/configuration"
uv run rua-dev migrate-control-groups profile "$before/profiles" --output "$after/profiles"
uv run rua-dev migrate-control-groups history "$before/$history" --output "$after/$history"
uv run rua-dev migrate-control-groups job "$before/job.json" --output "$after/job.json"
```

| Input | Result |
| --- | --- |
| `configuration` | Copies the complete store. Updates `controllers/*.json` and the desired, verified and provisioning settings in each top-level revision. Also accepts one controller, provisioning, group or revision JSON file. |
| `profile` | Updates a TOML file or a directory of profiles. Changes top-level `arms` and explicit `urdf_naming = "arm_prefixed"` to `control_groups` and `"group_prefixed"`. Preserves comments and backend settings. |
| `history` | Recovers the copied SQLite journal, converts submissions, run checkpoints and session devices, and checks database integrity and foreign keys. Leaves agent events, recording references, accounts and workspace ownership intact. |
| `job` | Converts one saved job, program, request, run or execution trace. An old compilation yields only the job source. An old execution manifest yields only its run. |

The converted database keeps pre-8 compilation payloads under
`invalidated_compilation` for audit. Converted traces show
`compilation: null` for those artifacts. Old compilation IDs remain historical
references. Never change a schema number by hand. [Compile the source](control-model.md#compile-before-running)
against the new targets and review the result before any new execution.
The converter cannot execute commands. It rejects unknown future schema
versions. Leave prepared actions, timing snapshots and temporary server
workspaces behind.

## Verify before reopening access

- Restore unchanged files beside the converted copies, including `server.json`,
  model assets, workspace storage and MCAP files. Preserve paths relative to
  `files_directory`, storage IDs and recording names. Use only the converted
  SQLite file at each new history path. Keep old journals with the backup.
- Check controller revisions, generation, retirement, serials, mount poses,
  selected groups and operator exclusions against the originals. The physical
  `composition.arms` and wrist placement's `arm` stay unchanged. Run
  `hebbian-rua-server check-setup` with the new `--config` and
  `--configuration-directory` to preview provisioning without starting devices.
  Regenerate pending configuration plans.
- Start the upgraded server in isolation. Compare robot IDs, workspace access,
  session end reasons and the original [job runs and traces](reference.md#durable-job-runs).
  Check request fingerprints, revision maps, command outcomes and synchronized
  move IDs. The old fingerprint deliberately remains tied to the original
  payload. Use the saved run ID for lookup. Resubmitting a rewritten request
  with that ID can return a conflict. Never replay jobs to validate history.
- If verification fails, stop the upgraded processes and restore the old
  binaries and complete backup together before accepting new work. Keep
  overlapping history exports on the same side of the migration when merging.

## Hosted deployments

The command operates on local files only. Coordinate the database changes
with the service owner before upgrading any writer. Test a restored copy
and switch the API, database readers and writers together.

- The external [configuration authority](controller-configuration.md#database-contract)
  must migrate all controller and group revisions and update validation and
  stored functions. Change the binding map from `arms` to `control_groups`
  and each profile binding's `profile_arm` to `profile_control_group`. Keep
  namespace, revisions, proof checks and canonical robot compositions intact.
- For [Postgres history](recording.md#postgres-run-history), apply the same
  payload changes to `rua_history.job_events` within each `api_group`.
  Preserve `_reservationAttempt`, fingerprints and sequence numbers. Archive
  obsolete compilations outside the active `compiled` lookup. In
  `rua_history.sessions.devices`, change only device kind `arm` to
  `control_group`. Keep session clients, accounts and end reasons intact.
- For individual exported `submitted` and `run_state` payloads, use the
  `job` command on a copy. It handles interactive selectors, source and
  continuation steps, preparation failures, `arm_busy` reasons and the
  move record's `group_id` to `synchronized_move_id` change. Never replace
  keys across arbitrary JSON. Group names, revision maps and agent tool
  results may contain the same words.
