# Use a LIBERO Panda with RUA

Run the black-bowl task between the plate and ramekin in `libero_spatial`
on CPU. Choose who controls the simulated Franka Panda.

| Mode | LIBERO controller | What RUA does |
| --- | --- | --- |
| `observe` | Native `OSC_POSE` | Reads seven joints while LIBERO applies scripted tool actions. |
| `joints` | Alternate `JOINT_POSITION` | Enables a simulated arm, moves every joint, rehomes and disables it. |

**Simulation only.** The first mode preserves the benchmark action interface.
The second uses the scene with a different controller. Both measure integration
and joint feedback. Neither attempts the task or reports a benchmark score.

## Run with existing installations

For the published `hebbian-rua==0.3.1` SDK and matching server, use the
[v0.3.1 example](https://github.com/Hebbian-Robotics/rua/tree/v0.3.1/examples/libero).
This revision also checks the effort unit reported for the Panda.

Use Linux, OSMesa and matching RUA SDK and server builds with joint-only
profiles, `external_observation`, `PlantConnection`, `gripper_access` and
per-group `effort_unit`. Build the wheels from the same checkout as this
example using the [wheel instructions](../../docs/external-observation.md#try-the-two-axis-example).
The example needs only the SDK and server wheels.

Run from this directory in the SDK environment. To try it outside the
checkout, first copy this directory or export it from the repository root.

```sh
example="$(mktemp -d /tmp/rua-libero.XXXXXXXX)"
git archive HEAD:examples/libero | tar -x -C "$example"
cd "$example"
```

With the dependencies installed, choose a mode.

```sh
export LIBERO_ROOT=/absolute/path/to/LIBERO
export LIBERO_PYTHON=/absolute/path/to/simulator/bin/python
python -m rua_libero observe /path/to/hebbian-rua-server
python -m rua_libero joints /path/to/hebbian-rua-server
```

Omit `LIBERO_ROOT` if that interpreter can import `libero.libero`. Omit
`LIBERO_PYTHON` if one interpreter supports both environments. The worker
needs Pydantic 2 and creates a temporary configuration unless you set
`LIBERO_CONFIG_PATH` to an existing configured directory.

## Reproduce the tested environments

We used Linux x86-64 with a [LIBERO checkout](https://github.com/Lifelong-Robot-Learning/LIBERO/tree/8f1084e3132a39270c3a13ebe37270a43ece2a01)
including its BDDL files and assets. MuJoCo 2.3.7 and robosuite 1.4.0 run
under Python 3.11. The SDK uses Python 3.12. With [uv](https://docs.astral.sh/uv/)
and OSMesa installed, point `WHEELS` to a directory holding the two matching
RUA wheels.

```sh
export LIBERO_ROOT=/absolute/path/to/LIBERO
export WHEELS=/absolute/path/to/wheels
uv venv --python 3.11 .simulation
uv pip install --python .simulation/bin/python -r requirements-libero.txt
uv venv --python 3.12 .rua
uv pip install --python .rua/bin/python \
  "$WHEELS"/hebbian_rua-*.whl "$WHEELS"/hebbian_rua_server-*.whl
export LIBERO_PYTHON="$PWD/.simulation/bin/python"
.rua/bin/python -m rua_libero observe .rua/bin/hebbian-rua-server
.rua/bin/python -m rua_libero joints .rua/bin/hebbian-rua-server
```

A standalone server executable also works with just the SDK wheel. Obtain
all external software and assets from their projects. These runs need no
weights, demonstrations, GPU, cameras or hardware.

## Read the SDK calls

[client.py](rua_libero/client.py) reads `client.control_group("panda").state()` and
shows the two joint-control jobs. [adapter.py](rua_libero/adapter.py) uses the public
SDK helpers. [scene.py](rua_libero/scene.py) owns the environment. The two interpreters
exchange [typed messages](rua_libero/protocol.py) over a private pipe.

- **Observe** uses `serve_observations` at 5 Hz. Each read returns the original
  monotonic acquisition timestamp. The scene independently advances 50 ms
  per action with a short pause between actions. The [assignment](model/observe/controllers/main.json)
  uses `hardware` to select the registered read-only socket backend. The
  backend provides no power or motion operations.
- **Joints** uses `PlantConnection` at 20 Hz in simulated time. For each powered
  step the worker converts absolute joint angles to normalized relative actions
  and supplies a neutral gripper input. It rejects out-of-range actions and
  checks the native goal against every RUA target. When unpowered, actuation
  stops and a passive brake sets viscous damping to 10,000 N·m·s/rad.
  Gravity and contacts continue. Small drift is expected. Power-up restores
  the original damping and actuator flags.

The [shared profile](model/panda.toml) and [local URDF](model/panda.urdf)
describe seven hinges. The two sliding fingers stay inside LIBERO.
RUA has no tool frame, collision model or gripper access for these groups.
The limits and brake model have no physical calibration. Keep them in simulation.

## Inspect the results

[The verifier](rua_libero/__main__.py) starts a private loopback server and prints the
temporary directory it leaves after stopping the processes. Use a short
local `TMPDIR` for Unix sockets. A missing media service warning is expected
because the example disables camera discovery.

- Both modes check that discovery and live state report `newton_metres`.
  `report.json` summarizes the checks. `comparison.json` pairs SDK readings
  with MuJoCo `qpos`, `qvel` and `qfrc_actuator` from `physics.jsonl`.
  The tolerance is `1e-10` in radians, radians per second and newton metres.
- The observer requires six distinct steps with movement on every joint.
  It uses a seeded reset. To restore a specific starting state, point
  `LIBERO_INITIAL_STATE` at one local numeric `.npy` vector for this exact
  task and simulator version. The worker disables pickle and checks exact
  restoration. No upstream state is included.
- Joint mode saves `move.json` and `rehome.json`. It requires every joint
  to travel over 0.015 rad, settle within 0.0035 rad of its target and the
  rest pose saved at enable, then report zero actuator torque after disable.
- Inspect `initial.json`, `adapter.log` and `server.log` for startup details.
