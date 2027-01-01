# Install from source

Build the server, controller and media companion from this checkout. This workflow
is exercised on Ubuntu 24.04 x86-64 and macOS 14+ (Apple Silicon).
Native Windows server operation is not validated for RUA.
For Windows setup considerations, see [Windows with WSL2](windows-wsl.md).
For optional container deployment on Linux, see [Build a RUA container image](../deploy/container/README.md).

If you only need to [connect a provisioned robot](controller.md#enrolling-a-remote-so-101)
or [publish a camera](cameras.md#publish-a-camera-from-another-computer),
[install the CLI](../cli/README.md#install-and-run-the-cli) on that machine.

## Clone the repository

If you already have a checkout, [prepare it](#prepare-the-checkout).

```sh
git clone https://github.com/Hebbian-Robotics/rua.git
cd rua
```

## Prepare the checkout

Install [uv](https://docs.astral.sh/uv/getting-started/installation/) and
[rustup](https://rustup.rs/). They use the versions in `.python-version` and
`rust-toolchain.toml`. Install the build tools for your platform.

- **Ubuntu** — `build-essential`, `pkg-config`, `libudev-dev`, `mold` and `protobuf-compiler`.
- **macOS** — Xcode Command Line Tools (`xcode-select --install`) and Homebrew's
  `protobuf`. Use the default Apple Clang compiler.

Prepare the robot profiles and models from the checkout root.

```sh
uv run rua-dev setup
```

Setup stages the pinned SO-101 profiles and models under `robots/so101/`.
Builds and runs can then use those files offline. Installed wheels need no setup step.
Sync the separate [Python example environment](../examples/python/README.md)
when you want to run those examples.

## Build matching adapter wheels

For the [robot examples](../robots/README.md#adding-a-model), build the SDK
and server from the same revision. Run these commands from the prepared checkout.

```sh
uv run rua-dev package component sdk dist
uv run rua-dev package component server dist
```

Install both local wheels in the adapter environment.

## Build the media companion

Install the [native prerequisites](https://github.com/Hebbian-Robotics/livekit-cameras/blob/main/CONTRIBUTING.md#native-rust)
and run the command for your OS. The server looks for `hebbian-rua-media`
beside its own binary, including when serving local snapshots.

On Linux, install Clang 21 and CMake. On x86, also install NASM for TurboJPEG SIMD support.

```sh
CC=clang-21 CXX=clang++-21 cargo build --locked -p rua-media
```

On macOS, use Apple Clang.

```sh
CC=clang CXX=clang++ cargo build --locked -p rua-media
```

## Start the server

For a physical arm, check the [calibration](so101-calibration.md) and
[build the media companion](#build-the-media-companion). For a simulated
arm, use the [MuJoCo startup commands](simulation.md#1-run-the-server-with-a-simulated-robot).

### Choose camera and recording options

| Features | Prerequisites | Option after `serve` |
| --- | --- | --- |
| LiveKit and recording (default) | [LiveKit credentials](cameras.md#configure-livekit) and [FFmpeg](recording.md#install-ffmpeg) | None |
| LiveKit without recording | LiveKit credentials | `--no-recording` |
| Local snapshots only | Media companion only | `--local-only-no-remote-cameras` |

Clients record their [session](sessions.md#record-the-session) by default. With either
option that turns recording off, connect with `--no-record` in the CLI and
examples or `record=False` in Python.

### Start with a registered arm

The following command builds the server and discovers a registered SO-101
on a fresh default setup. For automatic discovery, leave `RUA_DATABASE_URL`
and `RUA_MANAGEMENT_TOKEN` unset and use a database without controller records.
For a [LeRobot profile](so101-hardware.md#use-an-existing-lerobot-calibration), use
the command with `--config` in that guide instead.

```sh
cargo run --locked -p hebbian-rua-server -- serve
```

Keep the server running. In another terminal at the checkout root, run
the printed `controller --connection-file` command with
`target/debug/hebbian-rua-server`. See [local controller startup](controller.md#start-a-controller-on-the-server-host).
Wait for fresh feedback before enabling the arm.

If several arms are registered, see [selecting a USB adapter](so101-manual-control.md#automatically-select-a-registered-so-101).

### Choose the server database

RUA stores controller assignments, hardware bindings, configuration revisions,
camera registrations, workspaces, memberships, robot aliases and account
tokens in one database. By default it uses SQLite at
`$XDG_DATA_HOME/rua/workspaces.sqlite3`, falling back to
`$HOME/.local/share/rua/workspaces.sqlite3`. Give each independent server its
own database and keep it on persistent storage.

For a managed fleet, use the same [operator commands](controller-configuration.md#enable-local-configuration-management)
with either backend. Set `RUA_DATABASE_URL` in the server environment to
select a specific SQLite file or an existing PostgreSQL database. RUA
creates its tables on startup. With an explicit URL, a new database starts
with an empty fleet. Use the same URL and management settings on restart.

With `rua` and the separately installed `hebbian-rua-server` on your
`PATH`, start an instance using a dedicated SQLite file. Set
`RUA_MANAGEMENT_TOKEN` before starting to allow controller registration.

```sh
RUA_DATABASE_URL="sqlite://$HOME/.local/share/rua/lab.sqlite3" \
  rua server start --local-only-no-remote-cameras
```

For PostgreSQL, give the server role a dedicated database where it can
create the `rua_server` schema and its tables. PostgreSQL works without Supabase.
Keep credentials on the server. This example assumes a local database and
role named `rua`, with any required password supplied in `PGPASSWORD`.
You can explicitly disable TLS on a numeric loopback address.

```sh
export RUA_DATABASE_URL='postgresql://rua@127.0.0.1:5432/rua?sslmode=disable'
export RUA_HISTORY_DATABASE_URL="$RUA_DATABASE_URL"
export RUA_HISTORY_NAMESPACE=lab
rua server start --local-only-no-remote-cameras
```

This example stores [run and session history](recording.md#postgres-run-history)
in the same database under `rua_history`. Omit both history settings to keep
history in local SQLite files.

Remote connections verify the certificate and hostname. Use the database
server's DNS name and a trusted certificate. Store a URL containing credentials
in your service's secret configuration. If you enable shared camera viewer
revocation, use a direct PostgreSQL connection or session pooling. Recovery
holds a session lock to ensure only one server revokes pending grants.

The server restricts its SQLite file to the owner. Keep `server.json`,
profiles, models and calibration files available alongside the database.
[Run history and recordings](recording.md#postgres-run-history) have their
own storage settings.

## Local workspaces

Arms appear in **Default** until assigned elsewhere. To organize them from
the CLI, select your local API origin:

```sh
export RUA_API_URL=http://127.0.0.1:8792
rua workspaces list
rua control-groups list
rua workspaces create "Bench"
rua workspaces assign-control-group "Bench" "$CONTROL_GROUP_ID"
```

A signed-in workspace administrator can change access with
`rua workspaces set-member <workspace> <subject> <role>` and
`rua workspaces remove-member <workspace> <subject>`. The subject is the
account ID issued by the identity provider. Instances supporting email
invitations also accept `rua workspaces invite <workspace> <email>`.

Use `GET /v1/workspaces/assignments` to read memberships and assigned
arms together. The response includes an empty `control_groups` array if none are assigned.
Workspaces with no arms still appear in `workspaces`.

API clients can use `GET /v1/workspaces`, `GET /v1/robots`,
`GET /v1/workspaces/{workspace_id}/control-groups`, `POST /v1/workspaces` with a JSON
`name`, and `POST /v1/workspaces/{workspace_id}/control-groups` with a JSON `control_group_id`.

Without sign-in, clients share one operator identity. Workspaces organize
robots, and every client has access to every workspace. Use **Default**
unless you want separate groups of robots.

### Share a server without sign-in

By default only clients on the server computer can use the API. For a
private network, bind to the server's private IP and explicitly enable
unauthenticated access. Replace the example address with your own. This
example starts an empty SQLite fleet with recording disabled.

```sh
RUA_DATABASE_URL="sqlite://$HOME/rua-lab.sqlite3" \
  rua server start --http-address 10.0.0.5:8792 --allow-unauthenticated \
  --local-only-no-remote-cameras
```

**Anyone who can reach the API can control all robots, read available
recordings, change workspace assignments and claim enabled enrollment slots.**
Restrict access to trusted devices with your firewall or private network.
The server serves plain HTTP. For HTTPS, put a TLS proxy in front of it
and restrict direct access to the server port. For a hostname or reverse
proxy, set `RUA_UNAUTHENTICATED_ORIGIN=https://robots.example.com` on the
server and preserve the original Host header. Include the port for a
nonstandard port. Without that setting, use the listener's IP and port.

On another computer on that network, set the server URL and check access.

```sh
unset RUA_API_TOKEN
export RUA_API_URL=http://10.0.0.5:8792
rua workspaces list
rua robot list
```

No account or invitation is needed. For [remote robot enrollment](robot-enrollment.md#enroll-without-sign-in),
use the HTTPS API URL. The flag leaves fleet management credentials and
controller pairing in place. Remove it before enabling
`RUA_WORKSPACE_OIDC_CONFIG` for per-user access.

### Enable shared workspace API access

A self-hosted instance can enable the shared workspace API behind an HTTPS
reverse proxy. Bind Rua to loopback and set `RUA_WORKSPACE_OIDC_CONFIG` to
a JSON configuration file:

```json
{
  "api_url": "https://rua.example.com",
  "issuer": "https://identity.example.com/realms/rua",
  "audience": "rua-api",
  "cli_client_id": "rua-native",
  "scopes": ["openid", "offline_access", "rua-api"],
  "introspection_url": "https://identity.example.com/realms/rua/protocol/openid-connect/token/introspect",
  "introspection_client_id": "rua-server",
  "client_ip_header": "x-rua-client-ip",
  "operator_subject": "YOUR_OPERATOR_SUBJECT"
}
```

Set `RUA_WORKSPACE_INTROSPECTION_SECRET` to the confidential introspection
client's secret. Configure the provider to return the token issuer, audience,
subject, expiry, OAuth client ID and bearer token type in its introspection response.

For JWT access tokens you can omit the secret and replace both introspection
settings with `"verifier": "jwt_userinfo"` and `userinfo_url`. Use this only
if the issuer's endpoint verifies the entire JWT signature, rejects ID tokens
and returns the access token's `sub`. RUA checks `iss`, `aud`, `sub`, `exp` and
the CLI `client_id` in that token.

Register a public native client with callback `http://127.0.0.1:8764/oauth/callback`,
S256 PKCE, token endpoint authentication method `none`, and authorization
response issuer identification. Match the provider issuer exactly and request
scopes for an expiring API access token and a refresh token.

RUA publishes the CLI profile at `/rua-cloud.json`. A custom gateway must
publish `apiUrl`, `oidcIssuer`, `clientId` and any custom `scopes` there,
validate tokens and enforce workspace permissions.

Configure the HTTPS reverse proxy to overwrite
`client_ip_header` with a single client IP derived from the proxy's trusted
connection information. Keep the Rua port on loopback and route external
requests through that proxy so callers cannot supply their own client IP.

Optional `concurrency_limits` set `total` or `per_account` limits on
`camera_viewers`, `event_streams`, `robot_connections`, `downloads` and
`job_submissions`. Omitted limits are unlimited. Excess requests receive HTTP 429.

With the built-in catalog, the configured operator can create workspaces,
move arms and grant membership. API tokens cannot assign hardware.

To grant access, send `POST /v1/workspaces/{workspace_id}/members`
with a JSON `subject` from the configured identity provider and a `role`
of `member` or `admin`. Send `remove` as the role to revoke membership.
Workspace administrators can manage members of their own workspace. Other
accounts see only their assigned workspaces and arms.

Sign in to your self-hosted instance and manage personal API tokens with
`rua auth keys`:

```sh
rua auth login --cloud-url https://rua.example.com
rua auth keys list --api-url https://rua.example.com
```

Tokens can have read-only or control access. Copy the token when it is created and set
`RUA_API_TOKEN` and `RUA_API_URL` for your instance. Tokens expire after 90
days. They follow your current workspace memberships and cannot manage
workspaces, membership, or other credentials.

For multiple controllers, give each provisioning request its own loopback
`media_address`. Each controller is a separate robot, so access stays scoped to
its arms.

### Integrate a workspace identity provider

Set [`ServerExtensions::workspace`](../server/src/entrypoint.rs) to a function
that returns `WorkspaceExtensions` for the selected catalog. With this selector,
`serve` requires `RUA_WORKSPACE_CATALOG`. Supply a verifier in `identity`.
Return `SignInClient::ConnectedApp` for a token issued to an app the account
holder connected. The app can use their robots, but has no operator access and
cannot manage API tokens, workspaces, members or recordings.
When the verifier recognizes these apps, return `true` from
`accepts_connected_apps`. The server then tells MCP apps to sign in
with the configured issuer.
Set `verifier` in the shared identity configuration to the name understood
by the extension. The extension defines its provider-specific options and
verifies account credentials. RUA applies the workspace access policy to
the verified identity.

The built-in catalog uses the [server database](#choose-the-server-database).
For deployment-specific rules, supply `WorkspaceStorage` in the `storage` field.
Its `catalog` factory returns
[`PostgresCatalog`](../server/src/workspace_catalog.rs) with a connection pool,
transaction policy and workspace authority. Choose `InstanceOperators` for
server-managed assignments to served control groups. Choose `Catalog` when
the database enforces permissions and supplies inventory, including offline arms.
RUA manages membership, account tokens and viewer grants.
Return `Ok(None)` from `inventory` to use the server database for hardware
records, or [connect your inventory](controller-configuration.md#connect-your-inventory-and-workspace-catalog).

Shared mode serves workspace inventory, membership, arm feedback, and
controller commands and events. Controller-wide access requires permission to
every arm on that controller. Event streams and submitted jobs periodically
recheck their credential and workspace membership. When access ends, the server
closes the stream and requests cancellation of that job.

Shared viewers on LiveKit Cloud also lose their camera connection when their
workspace access ends. The server rechecks access while the viewer is connected.
If LiveKit cannot confirm the viewer’s presence for ten minutes, the server
ends the session. Keep the camera viewer journal on persistent storage.
At restart the server reconciles previous
grants in the background. It checks each room for late arrivals until the
original tokens expire and revokes connected viewers. A failed lookup never
counts as proof of departure. Use a single server process per journal.

Dashboard clients send a random `viewer_id` UUID on camera token requests and
reuse it for that page. A repeat request for the same account, robot and page
signals the previous viewer to close and receives HTTP 429 until cleanup
finishes. Retry with backoff and jitter. Separate pages use separate IDs.
Check the server logs for pending, active and closing viewer counts, cleanup
duration and LiveKit errors.

For self-hosted LiveKit, shared viewers use authorized HTTP snapshots
because LiveKit token revocation is a Cloud feature.

## Optional viewer

### Build the viewer

To build the TypeScript viewer, use the Node.js version in `.nvmrc` and the
pnpm version pinned in `package.json`. From the repository root:

```sh
pnpm install --frozen-lockfile
pnpm build
```

### Run the viewer locally

For an assigned arm, follow the [cloud viewer setup](cloud-quickstart.md#open-the-viewer).
For a self-managed arm, run `pnpm start:viewer` to serve
the built viewer and run the example agent backend. See the
[viewer setup](../examples/typescript/viewer/README.md).
For a first run, [verify manual control](getting-started.md#2-verify-manual-control)
before starting an agent.

## Updating a checkout

Run commands from the repository root. After pulling dependency changes, run
`uv sync` and `pnpm install --frozen-lockfile` (when using TypeScript).

| What changed | Command | When the change takes effect |
| --- | --- | --- |
| Rust server or hardware profile | [Start the server](#start-the-server) | Support and disable the arm, then stop the server before rebuilding. For a custom setup, pass `--config` with a [server configuration](controller.md#configuring-the-server). |
| Media companion | [Build the companion for your OS](#build-the-media-companion) | Restart the server to run the new companion. |
| Rust CLI | `cargo run --locked -p hebbian-rua --bin rua -- state` | Each invocation checks and builds the current source. An installed `rua` stays at its installed version. |
| Viewer and agent backend | `pnpm start:viewer` | Restart the viewer backend to load example changes. |
| TypeScript agent during development | `pnpm dev:agent` | Watches the agent and restarts on changes. |
| Viewer served by the example backend | `pnpm build` | Refresh the browser; no server restart is needed. |
| Viewer during development | `pnpm dev` | Viewer hot reload and agent server watch mode. |
| Rust SDK or PyO3 bindings | Run `uv sync` and restart the Python process to load the rebuilt extension. | The next Python process imports the new native module. |
| Python examples | Rerun the example command | Example changes load on the next process start. |

The Python examples pin the published wheel. The TypeScript examples use the
[workspace SDK](../typescript-client/README.md#package-builds). Run `pnpm test:package`
to verify the distributable SDK. `pnpm build` only updates the static viewer in
`dist/viewer`.
