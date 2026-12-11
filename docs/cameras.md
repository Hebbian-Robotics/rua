# Connect cameras to the RUA server with LiveKit

Set up cameras with LiveKit to watch live video, add a phone camera, or use
frames from the room in the CLI and SDK examples. The server publishes
configured USB cameras to its LiveKit room and serves JPEG snapshots by name.

## Connect a USB camera

1. If you run RUA from source, [build the media companion](#rua-configuration)
   once. On Raspberry Pi OS, install the
   TurboJPEG runtime when setting up the camera publisher.

   ```sh
   sudo apt install libturbojpeg0
   ```

   On Ubuntu, install `libturbojpeg`. The camera continues using the Rust
   decoder if TurboJPEG is unavailable.
2. We recommend installing the [LiveKit CLI](https://docs.livekit.io/reference/developer-tools/livekit-cli/).
   Run `lk cloud auth` as the OS user who runs the server
   and choose your project in the browser. Restart the server after setup.
   RUA reads the default project's credentials from `~/.livekit/cli-config.yaml`.
   If you have several projects, select one with `lk project set-default PROJECT`.
   See [LiveKit CLI authentication](https://docs.livekit.io/reference/developer-tools/livekit-cli/auth/).

   For manual setup, open your project in the [LiveKit Cloud dashboard](https://cloud.livekit.io/),
   copy its WebSocket URL, and open the project’s **API keys** page for the key and secret.
   If you missed the secret when creating your account or key, you may need to
   create a new API key. Save its secret when it is shown.
   Set all three variables in the server environment or its
   `.env` file. These take precedence over the CLI configuration. A partial
   set reports the missing variables. For a self-hosted server, use a URL
   reachable over `wss://` for phone cameras.

   ```dotenv
   LIVEKIT_URL=wss://your-project.livekit.cloud
   LIVEKIT_API_KEY=your-api-key
   LIVEKIT_API_SECRET=your-api-secret
   ```

3. [Install FFmpeg](recording.md#install-ffmpeg) or pass
   `--no-recording` to keep LiveKit streaming without recording. Connect the
   cameras and start the server using the
   [source start command](install-from-source.md#start-the-server).
   For a registered arm whose config includes a wrist-camera selector, RUA
   finds the capture device by USB vendor, product and serial. It waits if
   the camera is disconnected or if several physical devices match. A replug
   can be picked up while the server and viewer are running.

If an active capture stops delivering frames for five seconds, RUA releases
the stale capture process and looks up the USB camera again. LiveKit retries
its connection separately, so a room outage leaves healthy capture running.

Use `cargo run --locked -p hebbian-rua-server -- status --camera wrist` to see if a wrist snapshot is available.
The CLI and viewer distinguish a disconnected camera, multiple USB matches,
stalled capture, and a healthy capture waiting for LiveKit. To add cameras or
override an automatic selection, run these commands on the server host.

```sh
cargo run --locked -p hebbian-rua-server -- camera-devices
cargo run --locked -p hebbian-rua-server -- serve --camera wrist=2 --camera overhead=4
```

Replace `2` and `4` with the `device` values returned for your cameras. Repeat
`--camera NAME=DEVICE` with a distinct name for each device. On Linux, you can
also use a device path or persistent symlink. Pass `--camera wrist=none` to
turn off an automatic camera. The server publishes each configured USB camera
to the same LiveKit room.

From a source checkout with the media companion built, use
`uv run cargo run -p hebbian-rua-server -- camera-devices` and append the
`--camera` options to the source start command. With the arm disabled, briefly
cover the wrist lens and confirm that the `wrist` feed darkens.

### Registered arm camera selectors

`wrist` is the camera name expected by examples that use a gripper view.
Assign that name to the camera physically mounted on the arm, then verify
it in the preview.

The arm registry can supply shared selectors in `camera-defaults.toml`, keyed
by model variant. Each `arms/<USB-controller-serial>/cameras.toml` can override
an individual camera without changing calibration. For example:

```toml
[soft-gripper-camera]
wrist = "1234:abcd:CAMERA_SERIAL"
```

For a per-arm file, omit the model-variant heading. Use hexadecimal vendor
and product IDs followed by the USB serial. An explicit `--camera` flag takes
precedence over these files.

## Publish a camera from another computer

On the camera computer, [prepare the checkout](install-from-source.md#prepare-the-checkout), [build the media companion](#rua-configuration), and run `cargo build --locked -p hebbian-rua --bin rua`. From that checkout, list local devices and inspect the publisher options:

```sh
cargo run --locked -p hebbian-rua-server -- camera devices
cargo run --locked -p hebbian-rua-server -- camera livekit --help
```

To publish to a hosted arm from that checkout, sign in with `target/debug/rua auth login`, then find its ID with
`target/debug/rua arms list`. Use the device identifier from `cargo run --locked -p hebbian-rua-server -- camera devices`:

```sh
cargo run --locked -p hebbian-rua-server -- camera publish --arm ARM_ID --name wrist --device DEVICE
```

For a controller with multiple arms, publish to its room using the controller
ID returned by `GET /v1/controllers`.

```sh
cargo run --locked -p hebbian-rua-server -- camera publish --controller CONTROLLER_ID --name overview --device DEVICE
```

To send a camera to several separate arm rooms on the same LiveKit server,
repeat `--arm`. RUA requests publishing access for each arm through
the saved cloud session before starting one camera capture. Arms that share a
LiveKit room receive one publication in that room.

```sh
cargo run --locked -p hebbian-rua-server -- camera publish --arm ARM_A --arm ARM_B --name overview --device DEVICE
```


For a RUA server with LiveKit configured on the same computer, omit `--arm`.
Use `--server http://127.0.0.1:PORT` if it listens on a different port.

For a room outside RUA, use the bundled LiveKit command directly. Set
`LIVEKIT_URL` and `LIVEKIT_TOKEN` to the LiveKit server URL and a publishing
token issued for that room. Then run `cargo run --locked -p hebbian-rua-server -- camera livekit --name wrist --device DEVICE`
with the identifier returned by `cargo run --locked -p hebbian-rua-server -- camera devices`. Keep the publishing token
private and prefer the environment variable over passing it on the command line.

### Share a camera across arm groups

On a server with API groups, declare which group publishes each shared camera
and which other groups can watch it. Add this entry to the server JSON alongside
`api_groups`:

```json
{
  "shared_cameras": {
    "overview": {
      "publisher_group": "arm-a",
      "viewer_groups": ["arm-b", "arm-c"]
    }
  }
}
```

For a hosted server with `api_groups`, set a top-level
`media_room_namespace` to a deployment-specific UUID to keep controller and
shared camera rooms stable across server restarts. Use different UUIDs for
staging and production. Rotate the namespace when changing workspace
ownership or revoking room access, and reconnect publishers after rotation.

The keys under `shared_cameras` are camera names. Any native or external RUA
publisher can use a configured name. For a webcam attached to the camera host,
request a publishing grant for the publisher group only:

```sh
cargo run --locked -p hebbian-rua-server -- camera publish --arm ARM_A --name overview --device DEVICE
```

If the camera is configured as a native input of the publisher group, the
server sends it to the shared room automatically. To share an invited phone
camera, configure its `phone_<label>` name and create the invite from its
publisher group. The publishing group and the
listed viewer groups receive separate subscribe-only grants for that room.
Hosted RUA still authorizes access to each arm before forwarding requests.
Viewers, snapshot services and recordings include the shared feed alongside the
group's own cameras. Cameras absent from `shared_cameras` remain in their arm
group's room.

### Configure hosted camera publishing

A hosted origin needs LiveKit enabled and a dedicated issuer credential. Generate
one random UUID per deployment with `uuidgen --random` on Linux or `uuidgen` on
macOS. Store it in the deployment secrets and configure both sides:

1. Set `RUA_CAMERA_PUBLISH_ISSUER_TOKEN` in the RUA server environment, including
   for a hosted server that serves only one arm.
2. Set the same value as `CAMERA_PUBLISH_ISSUER_TOKEN` in the RUA Hosted gateway.
   For a custom gateway, check the user's arm assignment, then send the issuer
   credential as `Authorization: Bearer <issuer-credential>` when forwarding
   `POST /media/camera-publish-token`. Replace the user's authorization header.
3. Restart the server and apply the gateway configuration before trying
   `cargo run --locked -p hebbian-rua-server -- camera publish --arm ARM_ID`. A missing or invalid issuer value on a
   grouped server leaves token issuance unavailable. A mismatch between the
   gateway and server returns an invalid issuer credential error.

The issuer credential stays on the gateway and origin. Participants use their
regular RUA login.

## Watch a USB camera

1. With LiveKit configured and the server running, get a viewer token on the
   server host:

   ```sh
   curl --fail http://127.0.0.1:8792/media/access-token
   ```

2. Open the [hosted LiveKit Cameras page](https://hebbian-robotics.github.io/livekit-cameras/)
   and select **Room viewer**.
3. Paste the response’s `server_url` and `token` into the URL and token fields,
   then connect. The browser can preview the room's camera tracks while the
   CLI and agents request JPEGs by camera name. Keep the room token private.

Alternatively, paste the same URL and token into the **Custom** tab in
[LiveKit Meet](https://meet.livekit.io/?tab=custom).

Use the camera label you chose in SDK calls or example flags such as
`--camera wrist`. If you have the RUA server viewer installed, you can
also watch the feed under **Workspace**.

## Add a phone

With LiveKit configured, run
`cargo run --locked -p hebbian-rua --bin rua -- phone-invite overhead` from the
checkout root on the server host and open the printed URL on your phone.
You can also use the HTTP request below and open the response’s `url`. On the
camera page, select **Start streaming**, then allow camera access if the browser
asks. Check the feed under **Workspace** in the laptop viewer to confirm its
orientation and framing.

If camera access is denied, the camera page shows “Camera access was denied.”
Allow camera access for the camera page in the browser’s site settings, return
to the same tab, and select **Start streaming** again. If the page reloads or
loses its connection setup, reopen the original invite link or rescan its QR
code instead of refreshing. The camera page removes the invite credentials from
the address bar and keeps the connection settings in memory.

For a local server, run the viewer backend on the server host and connect it
over loopback. For RUA Cloud, connect the viewer with an account session or
control API key for the assigned controller. In **Workspace**, open
**Camera setup**.
Under **Remote camera**, enter a camera location and select
**Create invite**. On your phone, open the invite link or scan its QR code.
To connect manually, open **Manual LiveKit connection** in the viewer, then
paste its **LiveKit server URL** and **Publishing token** into the camera page
and select **Use connection**. The server creates the room name by default
and issues a one-hour publishing token with each invite. Keep the token private.

```sh
curl --fail http://127.0.0.1:8792/media/phone-invites \
  --json '{"label":"overhead"}'
```

The feed name is `phone_<label>`. An invite labeled `overhead` creates the
`phone_overhead` feed, and an invite labeled `table` creates `phone_table`. See the
[browser camera guide](https://github.com/Hebbian-Robotics/livekit-cameras#browser-camera)
for phone controls and custom hosting.

## Check a camera from the CLI

LiveKit camera names use 1–40 lowercase ASCII letters, digits or underscores.
Simulator snapshots use `sim_` followed by the renderer's view name. Use the
name returned by the camera list for snapshot, observation and job requests.

With the server running, list available camera names and save a JPEG from
the checkout root:

```sh
cargo run --locked -p hebbian-rua --bin rua -- camera list
cargo run --locked -p hebbian-rua --bin rua -- camera snapshot wrist --out wrist.jpg
```

If you installed the release wheel, use [its `rua` command](../cli/README.md).
Use the [hosted room viewer](#watch-a-usb-camera) for live playback.

## When LiveKit Cloud is unavailable

Use LiveKit Cloud for normal operation. If the server cannot reach it, the
viewer loses live video and agents lose USB and phone camera snapshots, because
both are read from the LiveKit room. A job that requires an unavailable camera
stops, and jobs requiring the camera can start once it returns. The options
below apply to the server from this checkout.

| | Local LiveKit server | Local camera fallback |
| --- | --- | --- |
| Setup | Install and run `livekit-server` | Restart with one flag |
| Live video in the example viewer | Yes, through LiveKit | Yes, as a JPEG preview |
| USB camera snapshots for agents and the CLI | Yes | Yes |
| Phone cameras | No | No |
| Recording | Available by default with FFmpeg | No |

Prefer the local LiveKit server when you can install it, since the server and
viewer run their normal LiveKit path.

### Run a local LiveKit server

Install `livekit-server` from the [LiveKit releases](https://github.com/livekit/livekit/releases)
or with `brew install livekit` on macOS, then start it on the server host:

```sh
livekit-server --dev
```

Point the server's `.env` at it and restart the server with your usual
arguments:

```dotenv
LIVEKIT_URL=ws://127.0.0.1:7880
LIVEKIT_API_KEY=devkey
LIVEKIT_API_SECRET=secret
```

`--dev` listens only on the server host and uses public placeholder keys, so
do not expose it to a network. Open the example viewer on the server host.
Phone invites are refused in this setup because the phone camera page can only
connect to a LiveKit server it reaches over `wss://`. Restore your LiveKit Cloud
values and restart the server when the service returns.

### Preview local cameras during an outage

Restart the server with `cargo run --locked -p hebbian-rua-server -- serve --local-only-no-remote-cameras` and keep
your existing `--camera NAME=DEVICE` arguments. Open or reload the
[example viewer](http://127.0.0.1:8793/viewer/) to see the local feeds under
**Cameras**. You can watch while a CLI command or Python agent controls the arm.
You can watch cameras without configuring a model provider.
[Example viewer setup](../examples/typescript/viewer/README.md)

Phone camera invites, remote feeds, and recording are disabled in this mode.
To keep LiveKit streaming on a host without FFmpeg, use `cargo run --locked -p hebbian-rua-server -- serve --no-recording`.

The viewer previews each camera by fetching its latest JPEG snapshot several
times a second, from the same USB capture used for model snapshots. Custom
clients can list the local feeds at `GET /media/local-cameras` and fetch frames
from `GET /cameras/{name}`. Simulator views are available as snapshots.

```sh
curl --fail http://127.0.0.1:8792/cameras
curl --fail http://127.0.0.1:8792/cameras/wrist --output wrist.jpg
```

The server limits concurrent forwarded camera requests and returns `503` when
the limit is reached or `504` when the media companion times out.

Pass `--disable-camera-forwarding` to the robot server to disable camera
listings and live snapshots on its HTTP address, including camera frames in
observations. Use `--media-address` to configure the media companion’s listening
address.
SDK clients use the robot server URL for cameras, observations, and job image history.

## RUA configuration

For source builds, install the [native prerequisites](https://github.com/Hebbian-Robotics/livekit-cameras/blob/main/CONTRIBUTING.md#native-rust)
and build `hebbian-rua-media` from the checkout root. RUA finds the companion
beside the server binary.

```sh
# Linux
CC=clang-21 CXX=clang++-21 cargo build -p livekit-cameras

# macOS
CC=clang CXX=clang++ cargo build -p livekit-cameras
```

On Linux, the embedded camera worker automatically enables direct decoding for
eligible MJPEG 4:2:2 frames when the TurboJPEG runtime is installed. Use
`libturbojpeg0` on Debian or `libturbojpeg` on Ubuntu. RUA's Linux server image
includes the runtime.

Restart the server after changing credentials. Each start creates a new room
unless you pass `--room NAME`. Give each running server a distinct room.
Recording also needs [FFmpeg](recording.md).

For a custom application, use SDK snapshots or publish compatible tracks to
the server’s LiveKit room for discovery, required-camera checks and recording.
Snapshot timestamps describe capture age. Robot feedback and camera frames
are separate observations.
