# Connect an MCP app

The RUA server offers robot tools over the
[Model Context Protocol](https://modelcontextprotocol.io) at `/mcp`. An AI app
that supports MCP over HTTP can see and control robots without the SDK or CLI.

| Tool | What it does | Needs a connection |
| --- | --- | --- |
| `list_robots` | Lists the robots your account can use, with their arms, cameras and readiness. Offline robots are included. | No |
| `observe_robot` | Returns one robot's current arm state and up to eight camera images. `wait_seconds` waits up to 10 seconds first. | No |
| `connect_robot` | Joins or starts a [session](sessions.md) and returns a `connection_id`. | |
| `disconnect_robot` | Leaves the session. Arms keep their power. | Yes |
| `power_on_arm` | Powers the motors. The arm holds its position. | Yes |
| `power_off_arm` | Returns the arm to its rest pose, then powers it off. | No |
| `preview_pose` | Checks whether poses are reachable, without moving. | No |
| `run_job` | Runs arm and gripper steps in order. | Yes |
| `get_job`, `cancel_job` | Checks or cancels a job by its `job_run_id`. | No |
| `rehome_arm` | Returns an arm to the pose it had when it was powered on. | Yes |
| `stop_arm` | Stops an arm, which holds its position. | No |

`run_job` waits about 20 seconds. If the job is still running, it returns a
`job_run_id` for the app to pass to `get_job`.

Positions are in millimetres and angles in degrees, as in the SDK's
[model view](model-output.md#model-views-in-the-adapters). Each call checks your
access to the robot, so a removed workspace member or revoked token stops
working immediately.

## Run history

The app runs its own model, so the server never sees its prompts or reasoning.
It records each call to its tools instead. An app's calls during one
[session](sessions.md) form one task in that robot's
[run history](recording.md), even if it reconnects. The task holds each tool
call with its arguments and result, without camera images or connection IDs.
Jobs the app starts link to the call that started them, with the app's name as
their operator. Calls made while the robot has no session belong to no task.
The app's outcome is unknown to the server, so the task has no finish event.

## Stay safe

An app with control permission can power on and move real arms. Keep the
workspace clear and be ready to cut power. The server marks the tools that move
or power an arm, so an app can ask you before it runs one. Whether it asks is up
to the app and your settings in it.

Ask the app to power off the arms before you leave. The session ends after
[30 minutes without use](sessions.md#idle-sessions), but a powered arm keeps
holding its position.

Clear a fault or approve recovery from the CLI or viewer, where someone can
inspect the arm first.

## Use a local server

A server without shared identity accepts apps on the same computer and needs
no token. With the [simulator](simulation.md) or your own arm running, add it to
Claude Code:

```sh
claude mcp add --transport http rua http://127.0.0.1:8000/mcp
```

Replace the address with the one your server prints as `HTTP on`.

## Use a shared server

Create an [account API token](cloud-quickstart.md#manage-account-api-tokens) and
send it as a bearer token. A read-only token can only list and observe robots and
check jobs:

```sh
claude mcp add --transport http rua https://rua.example.com/mcp \
  --header "Authorization: Bearer $RUA_API_TOKEN"
```

Apps can sign in through the browser instead when the server's
[identity provider](install-from-source.md#integrate-a-workspace-identity-provider)
accepts connected apps.
