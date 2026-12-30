# Example viewer

![RUA viewer workspace](viewer-preview.png)

For an assigned arm, start with the
[Hebbian RUA Cloud Quickstart](../../../docs/cloud-quickstart.md#open-the-viewer) to launch
and sign in to the viewer.

The example Node server hosts the React viewer and agent loop. For a local
server, [build and start the viewer](../../../docs/install-from-source.md#optional-viewer),
then open <http://127.0.0.1:8793/viewer/>. Pass `--api-url` or set
`RUA_API_URL` to connect to an API other than the local default
`http://127.0.0.1:8792`. The viewer waits for a local API that is still
starting. Pass `--robot` or set `RUA_ROBOT` when the API serves more than one
robot. Start a [server from the same checkout](../../../docs/install-from-source.md#start-the-server)
whenever available. Reserve [MuJoCo simulation](../../../docs/simulation.md) for
testing without hardware.
The viewer and reference agent use the TypeScript SDK from this workspace.
Each browser tab opens a session on the viewer backend. The backend connects
to the server through the TypeScript SDK and streams state to the tab.
Dragging previews a goal by default. In manual mode, select **Follow target
while dragging** to move the enabled arm as you drag. Release to brake and
hold. Switching away from the tab ends the gesture. Clicking **Move to goal** submits a one-step job
that the server owns through completion, cancellation, or a safety stop. The browser renders the robot
model, connects directly to LiveKit for live video, and decodes recordings
served through the example backend. The server owns capture and storage.

For a controller with several arms, select **Agent** before enabling the arms.
Enable each arm you plan to use from **Selected arm**. **Arms for this run**
defaults to the enabled arms. You can change that selection without changing
which arm the dropdown shows. Every selected arm must be holding before
the task can start. The agent can target any selected arm or include several selected
arms in the same job step.

## Example scope

The viewer accepts one user prompt per run. The model can take multiple
tool-calling turns to complete that prompt, and you can stop the run from
the viewer. Multi-turn user prompting, steering an active run with additional
instructions, and memory between runs are outside the example's scope. Saved
run history and recordings are available for review. Each new run starts with
a fresh model conversation.

## Use the viewer

In a narrow side pane, use the links at the top to switch between
**Workspace**, **Recordings**, and **Settings**. The **Workspace** shortcuts
jump to **Cameras**, **Control**, **Joint telemetry**, or **Run activity**.
**Stop arms** stays visible as you scroll.
The **Example viewer** banner also stays visible as you scroll. Use **Dismiss**
to hide it until you reload or reopen the viewer.

The viewer offers **Manual** and **Agent** with a normal startup. See
[arm controls](../../../docs/so101-manual-control.md#controls) for manual
operation and [the agent example](../agent/README.md) for model setup. Open
**Camera setup** in **Workspace** to connect a local or remote camera. See
[the camera guide](../../../docs/cameras.md) for connection details and
[the recording guide](../../../docs/recording.md) for capture and playback.

[Options when LiveKit Cloud is unavailable](../../../docs/cameras.md#when-livekit-cloud-is-unavailable)

## Run with Docker

The image runs the example viewer and its agent backend. Run the RUA server
and controller separately. The native commands above remain the development
workflow with hot reload.

From the checkout root:

```sh
docker build -f deploy/container/viewer.Dockerfile -t rua-viewer:local .
docker network create rua-viewer-local
docker run --rm --init --network rua-viewer-local \
  --publish 127.0.0.1:8793:8793 \
  --env AGENT_HOST=0.0.0.0 \
  --env RUA_API_URL=https://your-rua-server.example/ \
  rua-viewer:local
```

Open <http://127.0.0.1:8793/viewer/>. For a server on the same host, use
`host.docker.internal` on Docker Desktop. The server must listen on an address
reachable by the container. The viewer defaults to loopback. With port
publishing, the explicit `AGENT_HOST` override makes it reachable through
Docker, and the `127.0.0.1:` prefix keeps the published port local to your
computer. Containers on the same bridge can also reach the viewer and control
the arm. Use the dedicated network above and keep untrusted containers off it.

On Linux, use `--network host` in place of `--network rua-viewer-local`.
Omit both `--publish` and the `AGENT_HOST` override so the viewer listens
on host loopback. This also reaches a loopback-only server on the same host.
Use the same build command after editing the example to test your changes.
The release workflow publishes Linux x86-64 builds to
`ghcr.io/hebbian-robotics/rua-viewer:<release-tag>`.

## Connect to an authenticated server

For interactive use, [sign in with the CLI](../../../docs/cloud-quickstart.md#open-the-viewer).
The viewer can reuse that session. To connect without the CLI, set your
account token in the environment of the process starting the viewer.
Keep the token out of source control.

```dotenv
RUA_API_TOKEN=your-token
```

A `rua_cloud_account_` token selects Hebbian RUA Cloud automatically.
For JWTs and other tokens, set `RUA_API_URL` or pass `--api-url ORIGIN`.

Run `pnpm start:viewer` to discover the robots available to the token.
Use `--workspace NAME_OR_ID` to narrow the
list and `--robot ROBOT` or `--control-group CONTROL_GROUP_ID` to select a robot. `ROBOT` is a
robot ID, your alias for it or its location. A paired robot uses one
connection for both arms. With exactly one robot available, it is used
automatically.

Keep `.env` out of version control. If your token expires, replace it and
restart the viewer. The viewer backend sends the token to the configured
server over HTTPS or loopback HTTP. The browser does not receive the token.

For credentials that need automatic refresh, set
`HEBBIAN_RUA_BEARER_COMMAND` to a JSON array containing a trusted local
executable and its arguments. The viewer runs it without a shell. It must return
a JSON object containing `access_token` and `expires_at` (Unix seconds) on
standard output. The viewer checks the command periodically and can keep using
an unexpired credential while a refresh is in progress. Credentials stay in the
viewer backend and are sent only to the configured server origin. The viewer
listens on `127.0.0.1` in either authentication mode. `RUA_API_TOKEN` takes precedence over the credential command and saved CLI login.

For an authenticated container on Linux, use host networking and mount the
credential command into the container. Open the same local viewer URL.

```sh
docker run --rm --init --network host \
  --env RUA_API_URL=https://your-rua-server.example/ \
  --env 'HEBBIAN_RUA_BEARER_COMMAND=["/run/rua-credentials"]' \
  --mount type=bind,source="$PWD/rua-credentials",target=/run/rua-credentials,readonly \
  rua-viewer:local
```

The command must be executable by the container's `node` user, and its
interpreter and any dependencies must be available inside the image.
Credential-command mode requires host networking in Docker because the
viewer listens on the container's loopback interface. For Docker Desktop,
use the native viewer for this credential-command setup.

## Model API keys

Choose a provider in Agent Run. Open **Settings** to save its API key in
this browser profile. Settings also lets you replace or remove a browser key.
The Node backend receives the selected key for that run. For shared devices,
anyone using the same browser profile can use its saved keys.

To supply a key for all users of the viewer, set `OPENAI_API_KEY`,
`ANTHROPIC_API_KEY`, or `GEMINI_API_KEY` in the viewer environment or
repository’s `.env`. Change the value there and restart the viewer. Manual controls
and camera previews work without a model key.

Run history requires the saved provider, model, reasoning effort, and inference mode.
The viewer skips metadata missing those settings and output lines missing timestamps.

## Develop the viewer

From the repository root, run `pnpm dev` and open the Vite viewer URL. Start the
server separately.
Use `pnpm check` and `pnpm test:viewer` to check changes.

- [`src/app/`](src/app/) contains the page entry points and workspace. The full
  viewer entry point adds recording status to the live workspace. Playback has its own entry point.
- [`src/features/`](src/features/) contains the controls, cameras, scene,
  sessions, recordings, and settings.
- [`server/src/`](server/src/) hosts the [reference agent](../agent/README.md).
- The [session controls](src/features/session/session-controls.tsx) connect one
  browser tab to the robot through the viewer backend. An agent run connects
  separately. After a reload, connect within 30 seconds to stay in the
  same [session](../../../docs/sessions.md).
- The [TypeScript SDK](../../../typescript-client/README.md) owns server access
  and shared schemas. See the [server reference](../../../docs/reference.md#rua-server)
  to build a different viewer.
