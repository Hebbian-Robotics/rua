# RUA Cloud Quickstart

Use this guide when your organizer has set up the arm and assigned it to your
workspace. Have your sign-in email and the cloud connection details from your
organizer.

## Connect with the CLI

1. Install the [RUA CLI](../cli/README.md#install-and-run-the-cli).
2. If you are new to RUA Cloud, open the dashboard from your organizer, accept
   the Beta Terms when prompted, and verify your email. The CLI sign-in page
   requires an existing account. Accept your workspace invite with the same
   account if your organizer sent one.
3. Start sign-in and approve CLI access in the browser.

   ```sh
   rua auth login
   ```

   On SSH or a headless machine, [finish sign-in from another browser](#sign-in-from-a-remote-machine).

   The CLI reads the production profile from `https://app.hebbianrobotics.com`
   by default and prints the API URL it saved. For another deployment,
   pass its dashboard or gateway origin with
   `--cloud-url` or set `RUA_CLOUD_URL`. The origin must serve
   `/rua-cloud.json` with `apiUrl` and `clientId`. Rua Cloud uses an
   `authUrl` field for its hosted provider. A gateway that accepts access
   tokens from another OpenID Connect provider can publish `oidcIssuer`
   in its place. See [configuring CLI sign-in for a gateway](#configure-cli-sign-in-for-a-gateway).
   Run `rua auth logout` to clear the session.
4. Find your workspace and its robots. Replace `Lab` with your workspace
   name or UUID. Use the UUID if two workspaces have the same name.

   ```sh
   rua workspaces list
   rua arms robots --workspace Lab
   ```

5. Choose a robot by its `id`. A two-arm robot appears once. Check the
   listed arms and readiness, then read its state without moving it.

   ```sh
   rua --workspace Lab --robot ROBOT_ID state
   ```

   If the robot is offline, its assignment is still visible. Wait for the
   controller to connect and report fresh feedback before starting a run.

You can save a personal alias for that robot in this workspace. Other members
can choose their own names.

```sh
rua arms alias --workspace Lab --robot ROBOT_ID picker
rua --workspace Lab --robot picker state
```

Use `rua arms list` for the individual arm IDs and `rua arms controllers`
for controller addresses. To connect a viewer or agent directly, set
`RUA_API_URL` to the API origin printed at sign-in. Use the selected robot's
`controller_id` wherever the examples show `CONTROLLER_ID`.

```sh
export RUA_API_URL='API_URL'
```

Your saved sign-in is sufficient for interactive use. Workspace administrators
can create [arm-scoped API keys](#manage-arm-scoped-api-keys) for automation.

### Sign in from a remote machine

Run `rua auth login` in an interactive terminal on the remote machine. You
can use a regular SSH session without port forwarding.

1. Open the printed sign-in URL in your local browser and approve access.
2. If the browser cannot reach `127.0.0.1`, copy the **entire URL** from its
   address bar, including the query after `/oauth/callback?`.
3. Paste it directly into the waiting CLI prompt and press Enter. Input is
   hidden. The URL contains a one-time authorization code. Keep it private
   and out of shell commands.

The CLI waits up to five minutes for either the browser or the pasted URL.
If the browser completes sign-in automatically, skip the paste. The session is
saved on the remote machine, where you can continue with `rua workspaces list`.

A coding agent can reuse the saved session. Complete the initial sign-in in
an interactive terminal. Piped commands wait only for the browser callback
when running `auth login`. Other commands report missing credentials and
return without starting an interactive login.

## Run a terminal agent

The Python and TypeScript examples take an explicit bearer token. Install
[`jq`](https://jqlang.org/download/) to read the token from the CLI JSON output.
Run `jq --version` before continuing. After CLI sign-in, use the same
controller ID from the robot listing. Run these commands in the shell
where you will start the agent:

```sh
export HEBBIAN_RUA_SERVER_URL="${RUA_API_URL%/}/v1/controllers/CONTROLLER_ID"
unset RUA_API_TOKEN
RUA_API_TOKEN="$(rua auth token --api-url "$RUA_API_URL" | jq -er '.access_token')" &&
  export RUA_API_TOKEN
```

If token retrieval fails, check that `jq --version` works and that you are
signed in before starting the example. The token
expires at the `expires_at` timestamp returned by `rua auth token`. Request a
fresh token before each run. The examples use the exported token for the
duration of a run, so use a [control-scoped API key](#manage-arm-scoped-api-keys)
for unattended automation that needs longer-lived access.

With the connection configured, run the [Python agent example](../examples/python/README.md#run-an-agent)
or the [TypeScript agent example](../examples/typescript/agent/README.md). To
build your own, see [Write your own loop](write-your-own-loop.md).

## Open the viewer

1. [Connect with the CLI](#connect-with-the-cli) and keep `RUA_API_URL` set to
   your instance's API origin.
2. [Get the RUA source](install-from-source.md#prepare-the-checkout) and
   [build the example viewer](install-from-source.md#build-the-viewer).
3. From the RUA checkout, start the example with your saved CLI session:

   ```sh
   pnpm start:viewer --api-url "$RUA_API_URL"
   ```

4. With one robot, the viewer connects automatically, including when the
   robot has two arms. With several robots, choose one in the terminal or
   start with a workspace and a robot ID, location or personal alias.

   ```sh
   pnpm start:viewer --api-url "$RUA_API_URL" --workspace Lab --robot picker
   ```

   You can also pass `--arm ARM_ID` to select its robot. Open the URL printed
   by the viewer and leave the terminal running. **Selected arm** sets the arm
   for manual actions. **Arms for this run** selects the enabled arms an agent
   can use together.

If your organizer supplies a hosted viewer image, you can skip the source
build. Save `/rua-cloud.json` from your dashboard origin as `rua-cloud.json`,
then run the image from the directory containing that file:

```sh
docker run --rm --init --publish 127.0.0.1:8764:8793 \
  --mount type=bind,source="$PWD/rua-cloud.json",target=/etc/rua/rua-cloud.json,readonly \
  HOSTED_VIEWER_IMAGE
```

Open http://127.0.0.1:8764/ in your browser, sign in, and choose your arm.

Start by checking that the viewer shows current arm feedback. A model provider
key in **Settings** is needed only if you want to run an agent. Already
published camera feeds use the workspace's LiveKit project automatically.

## Configure CLI sign-in for a gateway

If your gateway already validates your provider's access tokens, publish
`/rua-cloud.json` on the HTTPS origin users give to `rua auth login --cloud-url`.
For example:

```json
{
  "apiUrl": "https://rua.example.com",
  "oidcIssuer": "https://identity.example.com/realms/rua",
  "clientId": "rua-native",
  "scopes": ["openid", "offline_access"]
}
```

Copy the exact `issuer` from your provider metadata into `oidcIssuer`,
including any trailing slash.

Register a public native client at your provider with callback
`http://127.0.0.1:8764/oauth/callback`. The provider must advertise S256 PKCE,
the `none` token endpoint authentication method, and issuer identification
in the authorization response. Request the scopes your provider needs to issue
an expiring access token for the Rua gateway and a refresh token. If omitted,
`scopes` defaults to `openid` and `offline_access`.

This profile configures the CLI. The gateway must validate the access token
and apply its own workspace permissions.

## Manage arm-scoped API keys

Workspace administrators can manage arm-scoped keys from the same account
session. Use the UUID from `rua workspaces list` and the arm ID from
`rua arms list`.

```sh
rua auth keys list --workspace WORKSPACE_ID
rua auth keys create --workspace WORKSPACE_ID --arm ARM_ID --label "Automation"
rua auth keys revoke --workspace WORKSPACE_ID KEY_ID
```

Creation prints the token once. The default scope is read. Pass
`--scope control` for scripts that need to send robot commands.

## If something is missing

- **No arm listed:** Check the sign-in email and workspace assignment.
- **Arm faulted or no feedback:** Ask the organizer to check the arm's power and
  controller connection.
- **No camera feed:** Ask which feed your organizer expects to be publishing.
  If you were asked to connect your own USB camera, see
  [camera publishing](cameras.md).
