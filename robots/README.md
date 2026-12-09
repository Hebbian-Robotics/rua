# Supported robots

| Model | Physical arm | Simulation |
| --- | --- | --- |
| [SO-101](so101/README.md) | Powered control for single-arm and bimanual setups | [MuJoCo](../docs/simulation.md) and the [simulator socket](../docs/simulators.md) |

The [fixed-feedback example](../docs/controller.md#adding-an-arm-backend) runs
without a robot and demonstrates an observation-only backend.

## Adding a model

Put its README, `profiles/`, and a minimal server configuration in
`robots/<model>/`. Pin downloaded models in `assets.toml`. Source setup stages
them in `model/`. Keep checked-in model assets and attribution in `assets/`.
Add the model to the table with its supported modes. Document joint order,
effort units, and which operations you verified.

Reuse an existing backend when it fits. For a new backend, follow the
[controller guide](../docs/controller.md#adding-an-arm-backend). Keep calibration,
device paths, and other per-installation settings in local configuration. Put
application demos in [examples](../examples/README.md).
