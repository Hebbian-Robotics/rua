# RUA Cloud Quickstart

Use this guide when your organizer has set up the arm and assigned it to your
workspace. Have your sign-in email and the dashboard URL from your organizer.

## Find your arm

1. Open the RUA Cloud dashboard, then sign in and verify your email if prompted.
2. Open the workspace invite from your organizer if your team uses invites.
3. Confirm that the assigned arm appears under **My Arms**. If the list is empty,
   ask the organizer to check the assignment for the email you signed in with.

## Open the viewer

1. Under **My Arms**, download **Viewer setup** and **Viewer launcher** into the
   same directory.
2. Install the [standalone RUA CLI](../README.md#install-the-rua-cli)
   and Node.js 24. Prepare a [RUA source checkout](install-from-source.md)
   and build the viewer from its root:

   ```sh
   pnpm install --frozen-lockfile
   pnpm build
   ```

3. From the directory with the downloads, start the viewer:

   ```sh
   node ./rua-cloud-viewer.mts --rua-dir /path/to/RUA --sign-in
   ```

4. Approve CLI sign-in in the browser, select your arm, and open the local
   URL printed by the launcher. Leave the terminal running. Later launches can
   reuse your saved session by omitting `--sign-in`.

If your organizer supplies a hosted viewer image, you can skip the source
build. Run the image with the downloaded setup file from the current directory:

```sh
docker run --rm --init --publish 127.0.0.1:8764:8793 \
  --mount type=bind,source="$PWD/rua-cloud.json",target=/etc/rua/rua-cloud.json,readonly \
  HOSTED_VIEWER_IMAGE
```

Open http://127.0.0.1:8764/ in your browser, sign in, and choose your arm.

Start by checking that the viewer shows current arm feedback. A model provider
key in **Settings** is needed only if you want to run an agent. Already
published camera feeds use the workspace's LiveKit project automatically.

## Connect with the CLI

Install the [standalone RUA CLI](../README.md#install-the-rua-cli).
Download **Viewer setup** from **My Arms** to get the environment's
`apiUrl`, `authUrl`, and `clientId`. Substitute those values below:

```sh
export RUA_API_URL='API_URL'
rua auth login --api-url "$RUA_API_URL" --auth-url 'AUTH_URL' --client-id 'CLIENT_ID'
rua arms list
rua arms controllers
```

Approve the browser sign-in when prompted. Use a controller ID from the last
command to run a read-only check:

```sh
rua client --server "$RUA_API_URL/v1/controllers/CONTROLLER_ID" state
```

Your saved sign-in is sufficient for interactive use. Workspace administrators
can create [arm-scoped API keys](../README.md#install-the-rua-cli) for automation.

## If something is missing

- **No arm in My Arms:** Check the sign-in email and workspace assignment.
- **Arm faulted or no feedback:** Ask the organizer to check the arm's power and
  controller connection.
- **No camera feed:** Ask which feed your organizer expects to be publishing.
  If you were asked to connect your own USB camera, see
  [camera publishing](cameras.md).
