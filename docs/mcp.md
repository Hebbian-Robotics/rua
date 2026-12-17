# Connect an MCP app

The RUA server offers robot tools over the
[Model Context Protocol](https://modelcontextprotocol.io) at `/mcp`. An AI app
that supports MCP over HTTP can use them without the SDK or CLI. The tools
read robots and cannot move them.

| Tool | What it returns |
| --- | --- |
| `list_robots` | The robots your account can use, with their arms, cameras and readiness. Offline robots are included. |
| `observe_robot` | One robot's current arm state and up to eight camera images. Pass a `robot_id` from `list_robots`. `wait_seconds` waits up to 10 seconds first. |

Positions are in millimetres and angles in degrees, as in the SDK's
[model view](model-output.md#model-views-in-the-adapters). Each call checks your
access to the robot, so a removed workspace member or revoked token stops
working immediately.

## Use a local server

A server without shared identity accepts apps on the same computer and needs
no token. With the [simulator](simulation.md) or your own arm running, add it to
Claude Code:

```sh
claude mcp add --transport http rua http://127.0.0.1:8000/mcp
```

Replace the address with the one your server prints as `HTTP on`.

## Use a shared server

Create a read-only [account API token](cloud-quickstart.md#manage-account-api-tokens)
and send it as a bearer token:

```sh
claude mcp add --transport http rua https://rua.example.com/mcp \
  --header "Authorization: Bearer $RUA_API_TOKEN"
```

Apps can sign in through the browser instead when the server's
[identity provider](install-from-source.md#integrate-a-workspace-identity-provider)
accepts connected apps.
