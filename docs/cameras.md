# Connect cameras to the RUA server with LiveKit

Set up cameras with LiveKit to watch live video, add a phone camera, or use
frames from the room in the CLI and SDK examples. The server publishes
configured USB cameras to its LiveKit room and serves JPEG snapshots by name.

## Configure LiveKit

Install the [LiveKit CLI](https://docs.livekit.io/reference/developer-tools/livekit-cli/).
As the user who runs the server, run `lk cloud auth` and choose your project
in the browser. RUA reads the default project from `~/.livekit/cli-config.yaml`.
Use `lk project set-default PROJECT` to switch projects.

For manual setup, copy the WebSocket URL from the [LiveKit Cloud dashboard](https://cloud.livekit.io/)
and the key and secret from **API keys**. Create a key if you no longer
have the secret and save it when shown. Set all three variables in the
server environment or its `.env` file. These override CLI credentials.
Browser cameras need a reachable `wss://` URL.

```dotenv
LIVEKIT_URL=wss://your-project.livekit.cloud
LIVEKIT_API_KEY=your-api-key
LIVEKIT_API_SECRET=your-api-secret
```

Restart the server after changing credentials. Support and disable any
connected arm first.

## Connect a USB camera

1. [Build the media companion](install-from-source.md#build-the-media-companion)
   and [configure LiveKit](#configure-livekit). On Linux, see the
   [optional TurboJPEG runtime](#rua-configuration).
2. [Install FFmpeg](recording.md#install-ffmpeg) for recording, or pass
   `--no-recording`. Connect the cameras and [start the server](install-from-source.md#start-the-server).
3. With the arm disabled, briefly cover the wrist lens and confirm that the
   `wrist` feed darkens in the [viewer](#watch-a-usb-camera).

For a [registered wrist camera](#registered-arm-camera-selectors), RUA selects
the device by USB vendor, product and serial. It waits while the camera is
disconnected or multiple devices match. You can reconnect the camera while
the server and viewer are running.

If an active capture stops delivering frames for five seconds, RUA releases
the stale capture process and looks up the USB camera again. LiveKit retries
its connection separately, so a room outage leaves healthy capture running.

Use the [server status check](reference.md#check-a-running-server) to test
the wrist snapshot. The CLI and viewer distinguish a disconnected camera,
multiple matches, stalled capture and a healthy capture waiting for LiveKit.

### Select a USB camera

To override automatic selection or add cameras, list devices on the server host.

```sh
cargo run --locked -p hebbian-rua-server -- camera devices
```

Support and disable any connected arm before restarting the server. Append
`--camera wrist=2 --camera overhead=4` to your [startup command](install-from-source.md#start-the-server),
replacing `2` and `4` with the listed `device` values. Give each camera a
distinct name. Linux also accepts a device path or persistent symlink.
Pass `--camera wrist=none` to turn off an automatic camera.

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

On the camera computer, [prepare the checkout](install-from-source.md#prepare-the-checkout),
[build the media companion](install-from-source.md#build-the-media-companion)
and run `cargo build --locked -p hebbian-rua --bin rua`. Use the
[device list](#select-a-usb-camera) on that computer to identify `DEVICE`.

To publish to a hosted robot, sign in with `target/debug/rua auth login` and
find its ID or alias with `target/debug/rua arms robots`.

```sh
cargo run --locked -p hebbian-rua-server -- camera publish --robot ROBOT --name wrist --device DEVICE
```

To send a camera to several robots on the same LiveKit server, repeat
`--robot`. RUA requests publishing access for each robot through
the saved cloud session before starting one camera capture. Robots that share a
LiveKit room receive one publication in that room.

```sh
cargo run --locked -p hebbian-rua-server -- camera publish --robot ROBOT_A --robot ROBOT_B --name overview --device DEVICE
```

For a RUA server with LiveKit configured on the same computer, omit `--robot`
when it serves one robot. Use `--api-url http://127.0.0.1:PORT` if it listens
on a different port.

For a room outside RUA, set `LIVEKIT_URL` and `LIVEKIT_TOKEN` to the server
URL and a publishing token issued for that room. Keep the token private and
out of command-line arguments.

```sh
cargo run --locked -p hebbian-rua-server -- camera livekit --name wrist --device DEVICE
```

### Share a camera across arm groups

On a managed server, cameras are records edited live with `rua operator cameras`
(`list`, `show`, `create`, `update --expected-revision N`) or through `/v1/cameras`
with the operator token. Each camera has a stable ID, a name, an optional
publisher, and the robots it is linked to. An edit applies to
running controllers without restarting them, and removing a robot's link
disconnects its viewers. Publishing and viewing are separate: the publisher's
own users see the feed only if its robot is linked too. Moving or clearing the
publisher removes the previous one from the room and rejects its earlier
publishing tokens. A USB publisher must be a controller provisioned with a
capture input of the camera's name; the port records the approved port alias.
To create a camera at an ID you choose, send `PUT` with
`If-None-Match: *` instead of `If-Match`. Every revision stays readable at
`/v1/cameras/{camera_id}/revisions/{revision}`:

```sh
curl -X PUT "$RUA_API_URL/v1/cameras/$CAMERA_ID" \
  -H "Authorization: Bearer $RUA_MANAGEMENT_TOKEN" -H 'If-Match: "3"' \
  -d '{"name":"overview","publisher":{"kind":"usb","controller":"arm-b","port":"usb-1"},
       "robots":["arm-a","arm-b"]}'
```

### Publish independently of a robot

On a managed server with LiveKit enabled, register a standalone camera
using an operator session. Leave the viewer list empty until you are ready
to share the feed. Use the returned UUID for `CAMERA_ID`.

```sh
printf '%s\n' '{"name":"bench","publisher":{"kind":"standalone"},"robots":[]}' | rua operator cameras create -
hebbian-rua-server camera devices
hebbian-rua-server camera publish --camera-id "$CAMERA_ID" --name bench --device "$DEVICE"
```

Run the publisher with the matching RUA CLI and media companion installed.
Use your hosted admin session or supply the publisher credential through
`RUA_API_TOKEN` for that process. Verify the lens manually when devices have
identical labels. Update `robots` at the current revision to grant viewing
access. Changing viewers keeps the publisher in the same room.

### Import shared cameras

The first time a managed server starts with shared cameras and none
registered, it imports `shared_cameras` from the server JSON. Each import keeps
the viewing access robots had: the publisher, and viewers whose saved
configuration selects the camera. On an unmanaged server,
declare which controller publishes each shared camera and which other
controllers can watch it. Add this entry to the server JSON alongside
`controllers`:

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

For a hosted server with several controllers, set a top-level
`media_room_namespace` to a deployment-specific UUID to keep controller and
shared camera rooms stable across server restarts. Use a distinct UUID for
each deployment. When changing workspace ownership, rotate the namespace and
reconnect publishers.

The keys under `shared_cameras` are camera names. Any native or external RUA
publisher can use a configured name. For a webcam attached to the camera host,
request a publishing grant for the publisher group only:

```sh
cargo run --locked -p hebbian-rua-server -- camera publish --robot ROBOT_A --name overview --device DEVICE
```

If the camera is configured as a native input of the publisher group, the
server sends it to the shared room automatically. To share a browser camera,
configure its exact camera name and create the invite from its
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
2. Configure the gateway to check the user's arm assignment, then send the issuer
   credential as `Authorization: Bearer <issuer-credential>` when forwarding
   `POST /v1/robots/{robot_id}/media/camera-publish-token`. Replace the user's authorization header.
3. Restart the server and apply the gateway configuration before trying
   `cargo run --locked -p hebbian-rua-server -- camera publish --robot ROBOT`. A missing or invalid issuer value on a
   grouped server leaves token issuance unavailable. A mismatch between the
   gateway and server returns an invalid issuer credential error.

The issuer credential stays on the gateway and origin. Participants use their
regular RUA login.

## Watch a USB camera

1. With LiveKit configured and the server running, get a viewer token on the
   server host:

   ```sh
   curl --fail http://127.0.0.1:8792/v1/robots
   ROBOT=ROBOT_ID_FROM_THE_LIST
   curl --fail "http://127.0.0.1:8792/v1/robots/$ROBOT/media/access-token"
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

With LiveKit configured, run `rua camera invite overhead --robot ROBOT_ID`.
From the checkout root on the server host, you can also run
`cargo run --locked -p hebbian-rua --bin rua -- camera invite overhead`.
Open the printed URL on a phone, tablet or laptop with a built-in or USB webcam.

For alternative ways to connect, add `--raw` to the invite command. Keep the
entire result private. Each invocation creates a new invite.

- Display the `qr_code_image` SVG data URL locally and scan it on the camera
  device. It encodes the same link as `url`.
- For manual setup, open [LiveKit Cameras](https://hebbian-robotics.github.io/livekit-cameras/),
  enter `server_url` and `token` in **Setup**, and save the connection.

Select **Start streaming**, grant camera access and select the intended
camera if several are available. Check `rua camera list --robot ROBOT_ID`
for the returned `camera_name` (`overhead` in this example).
Keep the page open and the device unlocked while streaming.

If camera access is denied, the camera page shows “Camera access was denied.”
Allow camera access for the camera page in the browser’s site settings, return
to the same tab, and select **Start streaming** again. If the page reloads or
loses its connection setup, reopen the original invite link or rescan its QR
code instead of refreshing. The camera page removes the invite credentials from
the address bar and keeps the connection settings in memory.

For a local server, run the viewer backend on the server host and connect it
over loopback. For Hebbian RUA Cloud, connect the viewer with an account session or
control API key for the assigned robot. In **Workspace**, open
**Camera setup**.
Under **Remote camera**, enter a camera location and select
**Create invite**. On your phone, open the invite link or scan its QR code.
To connect manually, open **Manual LiveKit connection** in the viewer, then
paste its **LiveKit server URL** and **Publishing token** into the camera page
and select **Save connection**. The server creates the room name by default
and issues a one-hour publishing token with each invite. Keep the token private.

```sh
curl --fail "http://127.0.0.1:8792/v1/robots/$ROBOT/media/camera-invites" \
  --json '{"label":"overhead"}'
```

The Rust and Python SDKs expose `camera_invite` and TypeScript exposes
`cameraInvite`. All return the same private fields as `rua camera invite --raw`.
Use `server_url` and `token` directly for manual setup. Treat the invite URL as
opaque. Update the server and clients together. The endpoint is now
`/media/camera-invites` and the page override is `--camera-page-url`
or `HEBBIAN_CAMERA_PAGE_URL`.

The label is the exact camera name. Browser invites reject names starting
with `sim_` because snapshots use that prefix for simulator views.
Choose a unique name to avoid replacing
another publisher in the same room. To keep an existing feed named
`phone_overhead`, run `rua camera invite phone_overhead`. Use the same name
in shared camera records, observations and jobs. See the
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
| Browser cameras | No | No |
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
Camera invites are refused in this setup because the browser camera page can only
connect to a LiveKit server it reaches over `wss://`. Restore your LiveKit Cloud
values and restart the server when the service returns.

### Preview local cameras during an outage

Support and disable any connected arm, then restart with
`--local-only-no-remote-cameras`. Keep your existing `--camera NAME=DEVICE`
arguments. Open or reload the
[example viewer](http://127.0.0.1:8793/viewer/) to see the local feeds under
**Cameras**. You can [run the viewer](../examples/typescript/viewer/README.md)
without a model provider while another client controls the arm.

Browser camera invites, remote feeds, and recording are disabled in this mode.

The viewer previews each camera by fetching its latest JPEG snapshot several
times a second, from the same USB capture used for model snapshots. Custom
clients can list the local feeds at `GET /v1/robots/{robot_id}/media/local-cameras`
and fetch frames from `GET /v1/robots/{robot_id}/cameras/{name}`. Simulator
views are available as snapshots.

```sh
curl --fail http://127.0.0.1:8792/v1/robots
ROBOT=ROBOT_ID_FROM_THE_LIST
curl --fail "http://127.0.0.1:8792/v1/robots/$ROBOT/cameras"
curl --fail "http://127.0.0.1:8792/v1/robots/$ROBOT/cameras/wrist" --output wrist.jpg
```

The server limits concurrent forwarded camera requests and returns `503` when
the limit is reached or `504` when the media companion times out.

Pass `--disable-camera-forwarding` to the robot server to disable camera
listings and live snapshots on its HTTP address, including camera frames in
observations. Use `--media-address` to configure the media companion’s listening
address.
SDK clients use the robot server URL for cameras, observations, and job image history.

## RUA configuration

See [source setup](install-from-source.md#build-the-media-companion) for
the media build and server startup options.

On Linux, the embedded camera worker automatically enables direct decoding for
eligible MJPEG 4:2:2 frames when the TurboJPEG runtime is installed. Use
`libturbojpeg0` on Debian or Raspberry Pi OS and `libturbojpeg` on Ubuntu.
Without it, the worker uses the Rust decoder.

Each server start creates a new room unless you pass `--room NAME`.
Give each running server a distinct room.

For a custom application, use SDK snapshots or publish compatible tracks to
the server’s LiveKit room for discovery, required-camera checks and recording.
Snapshot timestamps describe capture age. Robot feedback and camera frames
are separate observations.

For managed groups, add or remove a provisioned shared camera in the viewer
group's `cameras` configuration. Leave its port unset because the publisher
owns capture. On managed workspace connections with revocable LiveKit
credentials, the server revokes removed viewer grants while the workspace
viewer discovers added feeds. Active recordings drop removed rooms. Newly
assigned shared cameras are included when the next recording starts.
