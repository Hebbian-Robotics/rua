# Connect an MCP app (experimental)

The RUA server offers robot tools over the
[Model Context Protocol](https://modelcontextprotocol.io) at `/mcp`. This is
experimental and may change without notice. The tools and their behavior are
defined in the [server code](../server/src/run/groups/workspaces/mcp.rs).

An app with control permission can power on and move real arms. Keep the
workspace clear and be ready to cut power.

With a local server on the default address:

```sh
claude mcp add --transport http rua http://127.0.0.1:8792/mcp
```

With a shared server, send an
[account API token](cloud-quickstart.md#manage-account-api-tokens):

```sh
claude mcp add --transport http rua https://rua.example.com/mcp \
  --header "Authorization: Bearer $RUA_API_TOKEN"
```
