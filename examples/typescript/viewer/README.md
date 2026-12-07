# Example viewer

![RUA viewer workspace](viewer-preview.png)

The example Node server hosts the React viewer and agent loop. Run `pnpm build` and
`pnpm start:viewer`, then open <http://127.0.0.1:8793/viewer/>. Set
`HEBBIAN_RUA_SERVER_URL` to connect to a server other than the local default.
Use `HEBBIAN_MEDIA_SERVER` to forward camera requests to a separate media service.
Both URLs can include a path prefix such as `/rua` or `/media`. Follow the
[viewer build instructions](../../../docs/install-from-source.md#optional-viewer)
and start a server with [a real arm connected](../../../docs/getting-started.md)
whenever available. Reserve [MuJoCo simulation](../../../docs/simulation.md) for
testing without hardware.
The viewer and reference agent use the published TypeScript SDK pinned in their
package manifests. Use a server that implements the pinned SDK's API. To try
SDK changes from source, see [Package builds](../../../typescript-client/README.md#package-builds).
Each browser tab opens a session on the viewer backend. The backend connects
to the server through the TypeScript SDK, streams state to the tab, and
releases its manual lease when the session ends. The browser renders the robot
model, connects directly to LiveKit for live video, and decodes recordings
served through the example backend. The server owns capture and storage.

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

## Connect to RUA Cloud

Accept your workspace invite and have an administrator assign your arm. Use a
RUA CLI build with `rua auth token`, and download `rua-cloud.json` from your RUA
Cloud dashboard origin. The file contains public connection settings for that
environment. Use the file provided by the operator you trust.

From a prepared source checkout, run:

```sh
pnpm build
pnpm start:viewer --cloud-config /path/to/rua-cloud.json --sign-in
```

Approve sign-in in the browser, then pick an assigned arm when prompted. A
single assignment is selected automatically. Open the local viewer URL printed
by the launcher. On subsequent launches, omit `--sign-in` to reuse the saved
account session. Use `--arm ARM_ID` to select an assignment non-interactively,
or set `RUA_CLOUD_CONFIG` to reuse the configuration file path.

The local viewer uses your account for arm control and requests camera access
from the hosted server. Add a model provider key in Viewer Settings to run an
agent. The viewer listens on loopback in this mode. The local server setup
continues to use the default command above.

## Model API keys

Choose a provider in Agent Run. Follow **Set key** to save its API key in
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
  viewer entry point adds recording controls and auto-record callbacks to the
  live workspace. Playback has its own entry point.
- [`src/features/`](src/features/) contains the controls, cameras, scene,
  recordings, and settings.
- [`server/src/`](server/src/) hosts the [reference agent](../agent/README.md).
- The [TypeScript SDK](../../../typescript-client/README.md) owns server access
  and shared schemas. See the [server reference](../../../docs/reference.md#rua-server)
  to build a different viewer.
