# Examples

If you have an assigned arm, use the [Hebbian RUA Cloud Quickstart](../docs/cloud-quickstart.md)
to sign in and verify live feedback before running an example. To run your own
arm locally, follow the [SO-101 quickstart](../docs/getting-started.md). Use
[MuJoCo](../docs/simulation.md) for testing without hardware.

| Example | What to try |
| --- | --- |
| [Browser viewer](typescript/viewer/README.md) | See live arm state and cameras, control the arm, run an agent, and review recordings. |
| [Skyfall](https://github.com/Hebbian-Robotics/skyfall) | Give a computer-use agent a browser interface to control an arm, with an interactive job for repeated steering inputs. |
| [Python examples](python/README.md) | Use the Python SDK to read arm state, preview a move, or write an agent loop. |
| [TypeScript agent](typescript/agent/README.md) | Run the reference agent from the terminal or import its loop. |
| [Example applications](applications/README.md) | Inspect blocks or answer questions about an image using the wrist camera. |
| [MuJoCo](mujoco_sim/README.md) | Run the server with a simulated robot with one or two SO-101 arms. |
| [LIBERO](libero/README.md) | Read a Panda in the native task environment or run a seven-joint move and rehome in a joint-position simulation. |
| [Mobile manipulator](../docs/controller-configuration.md#drive-a-base-with-two-arms) | Coordinate a base and two arms on the local stand-in. |
| [Rotary joint](rotary_joint/README.md) | Move a turntable on the local stand-in without a tool, jaws or gripper. |
| [External observation](../docs/external-observation.md) | Install a two-axis sensor driver with its own model and watch live, read-only feedback. |

Each example guide describes its scope, including behavior you would need to
add when adapting the example.

See [Write your own loop](../docs/write-your-own-loop.md) and the
[Python](../hebbian_rua/client/README.md), [Rust](../sdk/README.md), and
[TypeScript](../typescript-client/README.md) SDK guides when you’re ready to
build your own agent.
