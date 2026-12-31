# Try robot enrollment from source

A workspace administrator can pair a stand-in or a calibrated SO-101.
Another workspace member can then connect by name. It requires a server built from this
checkout with enrollment enabled. The public cloud and released CLI do not
offer this workflow yet.

## On a shared test server

Use an instance with [shared sign-in](install-from-source.md#enable-shared-workspace-api-access)
and the built-in workspace catalog. Set `RUA_CLOUD_URL` on both computers to
your test instance's sign-in origin. The robot computer needs the Unix CLI,
its matching controller companion and a trusted TLS connection to the
controller endpoint.

On the robot computer, sign in as a workspace admin. Leave the controller
running in the foreground.

```sh
rua auth login
rua robot add bench --workspace Lab
rua controller start
```

You can omit `--workspace` if you administer only one workspace. The server
assigns the robot to that workspace and chooses its profile. The CLI redeems
the pairing code and saves a private controller connection. On later starts,
run only `rua controller start`. To register a second controller on this host,
give both commands a separate `--connection-file` path.

Both commands use `$XDG_CONFIG_HOME/rua/controller.json` when
`XDG_CONFIG_HOME` is an absolute path. Otherwise they use
`$HOME/.config/rua/controller.json`. If pairing fails before the code is
redeemed, correct the reported problem and retry the same command within
15 minutes. If the code was redeemed but the file could not be saved,
contact the server operator.

On the other computer, sign in as a member of Lab. Wait for fresh feedback
in the robot listing before connecting.

```sh
rua auth login
rua robot list --workspace Lab
rua connect --robot bench --no-record
rua state --robot bench
rua disconnect --robot bench
```

If the same name appears in several workspaces, pass the robot ID from the
listing. Each member uses their own sign-in. Keep the controller connection
file on the robot computer.

## Enroll without sign-in

On a [private network](install-from-source.md#share-a-server-without-sign-in),
start the server with `--allow-unauthenticated` and the same enrollment
settings, management token and controller root key as in the local example.
Keep those secrets on the server. Use an HTTPS proxy for the API, preserve
the original Host header and set `RUA_UNAUTHENTICATED_ORIGIN=https://robots.example.com`
on the server to match the public API address. Give the
controller listener its own reachable HTTPS endpoint, trusted certificate
and matching private key. The example's loopback addresses only work on
the same computer.

On the robot computer, select the HTTPS API and pair a stand-in. Remote
enrollment requires HTTPS because the response contains a pairing code.
Pass `--workspace Lab` if there is more than one workspace.

```sh
unset RUA_API_TOKEN
export RUA_API_URL=https://robots.example.com
rua robot add bench
rua controller start
```

On the second computer set the same `RUA_API_URL` and leave
`RUA_API_TOKEN` unset. Follow the robot listing and connection steps
above, skipping sign-in. Anyone with access can operate the robot.

## Pair a calibrated SO-101

The server operator must opt in to physical enrollment by setting
`"allow_so101": true` on a dedicated `robot_enrollment` listener like
the one below. Its default profile must still be a stand-in. Restrict the
listener to the intended `workspace_id` on a shared server. Install the
[SO-101 assets](install-from-source.md) on the server.

On the robot computer, finish [SO-101 calibration](so101-calibration.md)
first. Connect the calibrated adapter and use its USB serial in place of
`ARM_A`. The CLI reads the local SO-101 registry, including
`SO101_SETUP_DIRECTORY` if set.

```sh
rua robot add bench --workspace Lab --so101 ARM_A
```

This sends the adapter serial and the validated settings from `setup.toml`
and `calibration.json` to your server. The server keeps that snapshot with
the new controller. Pairing does not start motor control. Review who has
access to the workspace before running `rua controller start`. Members
can command the arm while the controller runs.

Use matching controller and server builds. The controller checks the local
setup, assigned adapter, calibration, model and control settings before
binding the device. A changed calibration requires a fresh enrollment.
This path supports one arm without custom `power.toml` or `motion.toml`
overrides, cameras or a separate motor runtime. Keep any required local
safety limits in place and use operator provisioning for other setups.

## Run both sides locally on Linux

[Prepare the checkout](install-from-source.md#prepare-the-checkout) and run
the following in Bash from its root. This example uses a temporary directory,
an empty fleet, a dedicated SQLite database and one simulated turntable.
Use a trusted machine. All local users can act as the operator in loopback mode.

```sh
cargo build --locked -p hebbian-rua --bin rua -p hebbian-rua-server \
  --bin hebbian-rua-controller --bin hebbian-rua-server
export PATH="$PWD/target/debug:$PATH"
demo=$(mktemp -d)
cp examples/rotary_joint/turntable.{toml,urdf} "$demo/"
openssl req -newkey rsa:2048 -nodes -x509 -days 1 -subj /CN=localhost \
  -addext 'subjectAltName=DNS:localhost,IP:127.0.0.1' \
  -addext 'basicConstraints=critical,CA:FALSE' \
  -keyout "$demo/key.pem" -out "$demo/cert.pem"
cat > "$demo/server.json" <<'JSON'
{
  "robot_enrollment": [{
    "address": "127.0.0.1:8793",
    "endpoint": "https://localhost:8793",
    "tls_certificate": "cert.pem",
    "tls_key": "key.pem",
    "profile": "turntable.toml",
    "profile_control_group": "turntable"
  }]
}
JSON
unset RUA_API_TOKEN RUA_WORKSPACE_OIDC_CONFIG RUA_ROBOT
export RUA_API_URL=http://127.0.0.1:8792
RUA_MANAGEMENT_TOKEN="$(openssl rand -hex 32)" \
RUA_CONTROLLER_ROOT_KEY="$(openssl rand -hex 32)" \
RUA_DATABASE_URL="sqlite://$demo/rua.sqlite3" \
SSL_CERT_FILE="$demo/cert.pem" \
hebbian-rua-server serve --config "$demo/server.json" \
  --profile-directory "$PWD/robots" \
  --work-directory "$demo/work" --recordings-directory "$demo/recordings" \
  --http-address 127.0.0.1:8792 --media-address 127.0.0.1:0 \
  --local-only-no-remote-cameras &
server_pid=$!
```

Wait for the HTTP address, then run these commands in the same shell.
The temporary certificate is trusted only for this example.

```sh
export XDG_CONFIG_HOME="$demo/robot"
SSL_CERT_FILE="$demo/cert.pem" rua robot add bench
SSL_CERT_FILE="$demo/cert.pem" rua controller start &
controller_pid=$!
export XDG_CONFIG_HOME="$demo/client"
rua robot list
```

Repeat `rua robot list` until `feedback_fresh` is true, then read state and
stop the example.

```sh
rua connect --robot bench --no-record
rua state --robot bench
rua disconnect --robot bench
kill "$controller_pid" "$server_pid"
```

Close the example shell to restore your environment. The generated server
secrets last for one run. For persistent setups, keep the same controller
root key, management token, database, server settings and TLS files across
restarts. To try PostgreSQL, [set the server database URL](install-from-source.md#choose-the-server-database)
before starting the server. The CLI commands stay the same.

## Limits of the experiment

- Enrollment is disabled by default. A managed server using the built-in
  SQLite or PostgreSQL catalog needs a
  dedicated HTTPS listener per robot. For multiple robots, give each entry
  its own `address`, `endpoint` and loopback `media_address` with a distinct
  port, even with cameras disabled. An optional `workspace_id` on a listener
  restricts it to one workspace. Otherwise any workspace admin can claim it.
- Without the explicit SO-101 option, enrollment pairs a stand-in. The
  local example uses no motors or cameras.
- If the enrollment response is lost, repeat the same command on the same
  computer within 15 minutes. A redeemed code cannot be recovered. Expired
  or abandoned reservations still occupy a listener. Automatic reclamation
  and credential replacement are outside this experiment.
