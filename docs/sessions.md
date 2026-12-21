# Connect to a robot

Connect before you enable an arm or run a job. The first client to connect
starts a **session**, and the session ends when the last client disconnects.
Everyone connected to a robot shares its one session, its recording and
control of its arms.

| You can always | You need to be connected to |
| --- | --- |
| Read state, cameras and history | Enable an arm |
| Stop or disable an arm | Move an arm or run a job |
| Clear a fault or approve recovery | |

## Connect and disconnect

| Client | Connect | Disconnect | End for everyone |
| --- | --- | --- | --- |
| CLI | `rua connect` | `rua disconnect` | `rua disconnect --all` |
| Python | `async with client.session():` | On leaving the block | `await client.disconnect_everyone()` |
| TypeScript | `await client.connectToRobot()` | `await client.disconnectFromRobot()` | `await client.disconnectEveryone()` |
| Rust | `client.connect_to_robot(&request).await?` | `client.disconnect_from_robot().await?` | `client.disconnect_everyone().await?` |
| Viewer | **Connect & Enable** | **Disable & Disconnect** | **End for everyone…** |

Each program, viewer tab and computer running the CLI connects for itself.
Python also has `connect_to_robot()` and `disconnect_from_robot()` for a
connection that outlives one block. TypeScript has
`client.withSession(options, run)`, which disconnects when `run` finishes.

The viewer disconnects automatically after you disable the last arm only if
every arm is confirmed off. If an arm faults or loses communication, you can
choose **Disconnect** once no arm reports holding or moving. Disconnecting
does not turn off arm power.

A connection lasts while its client is running and online. If a client closes,
sleeps or loses its network, the server removes it after 30 seconds. It then
needs to connect again. An MCP app has no program running between
messages, so it stays connected until it disconnects or the session ends.

### Idle sessions

A session ends after 30 minutes without use, for every client. This stops a
forgotten session and its recording from running on. Connecting, enabling an arm
and running a job count as use, and a running job never ends its own session.
Watching the robot does not count. Connect again to start a new session.

### Share one CLI connection

`rua connect` starts a background process that keeps the connection open.
Every shell and coding agent on the computer uses it, so several agents can
work with different arms of one robot in the same session.

```sh
rua connect
rua enable arm
rua job run steps.json --purpose "Inspect the part"
rua disable arm
rua disconnect
```

Running `rua connect` again keeps the existing connection. `rua disconnect`
disconnects everything on this computer that shares it. To work separately,
pass `--connection NAME` to each command or set `RUA_CONNECTION`.

The computer has to stay on and online. In a container or job runner that
stops background processes, keep `rua connect --foreground` running beside
your commands.

## Record the session

Sessions are recorded from start to end by default. If the server cannot
record, connecting fails and says why. To start a session without a recording,
use `rua connect --no-record`, `client.session(record=False)` in Python,
`connectToRobot({ record: false })` in TypeScript, or turn off **Record
sessions** in the viewer's **Settings**. The viewer never asks a server started
without recording to record.

By default the first client decides. Set `RUA_RECORDING_POLICY=required` on
the server to require recording for every session. Clients can check
`recording_required` in the robot capabilities. A request to opt out is
rejected, and a recorder startup failure prevents the session from starting.
Unset the variable or set it to `optional` to restore client choice.

On a server with optional recording, a client joining later keeps the first
client’s choice. The
session shows the recording's name. See [recording](recording.md) for setup
and playback.

## Require a minimum client version

Set `RUA_MIN_CLIENT_VERSION=1.2.3` (example) when starting the server to
require that release or newer for robot discovery and all robot endpoints.
Leave it unset to accept any client. The CLI and SDKs send their package
version automatically. Custom HTTP clients must send `X-Rua-Client-Version`
with the RUA release they implement. This check does not replace
authentication. Publish clients before raising the minimum.

## How a session ends

A session ends when:

- the last client disconnects
- someone ends it for everyone
- nobody uses the robot for 30 minutes
- the robot’s controller is reassigned
- the server shuts down
- a hosted service stops allowing the workspace to use the robot. Commands then say why.

A controller outage can interrupt a job. The session stays open while the client remains connected and the usual idle deadline still applies.

A running job finishes first. Meanwhile the session is `ending` and refuses new
work. Ending a session never turns off an arm. Disable the arms before you
leave, or they keep holding their position with nobody connected.

Configuration and camera assignment changes wait until the session has ended.

## Look back at sessions

```sh
rua session status
rua session list --last 7d
```

`status` shows who is connected. `list` shows earlier sessions with their
clients, arms, cameras, times, recording and the reason each one ended. The
SDKs have the same queries as `get_session` and `search_sessions`
(`getSession` and `searchSessions` in TypeScript).

Jobs, agent events and recordings belong to the session they ran in. A history
search covers everything by default. To narrow it, pass any number of
`session_ids`, a `from_unix_nano` and `until_unix_nano` range, or both:

```python
from hebbian_rua.client.contract.server_api import HistoryQuery

sessions = (await client.search_sessions()).sessions
matches = await client.search_history(
    HistoryQuery(session_ids=[session.id for session in sessions[:2]])
)
```

In the viewer, choose sessions under **History**. Work from before sessions
existed has no session and appears in every unfiltered search. The server keeps
session records when it deletes old history.
