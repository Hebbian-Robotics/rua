# Simulate the SO-101 with MuJoCo

This fixture runs one or two virtual SO-101 arms using the same server and
control APIs as hardware. Follow the [MuJoCo quickstart](../../docs/simulation.md)
to start the server and controller, launch MuJoCo, and try an example with the checkout SDK.
The standalone fixture environment pins the published Python SDK for use with
a server from the matching release.

- [`profiles/`](profiles/) contains the single-arm and bimanual robot profiles.
- [`scene.py`](scene.py) assembles the arm and table from the SO-101 model.
- [`sim_plant.py`](sim_plant.py) connects the MuJoCo plant to the controller.
- [`camera_server.py`](camera_server.py) serves overview and wrist snapshots.

## Example scope

The fixture supplies simulated arm state, motion, and camera snapshots to a
server. Bring a separate client or agent to send commands. Physical hardware
validation is outside the fixture's scope, including real camera behavior
and motion clearance on your server.

The stock SO-101 profiles report load as a percentage based on the lead of
the target over the measured joint. For profiles that report actuator force,
the fixture caps that force below the configured limit. See
[profile effort units](../../docs/simulators.md#profile-effort-units) for
an example using newton-metres.

For another simulator, see the [simulator adapter contract](../../docs/simulators.md).
