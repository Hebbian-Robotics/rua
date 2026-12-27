# SO-101

Start with the [hardware quickstart](../../docs/getting-started.md) or
[MuJoCo](../../docs/simulation.md). Both support one or two arms. A single
arm can also use a compatible [learned pose policy](../../docs/hardware.md#learned-policies).

The [SO-101 repository](https://github.com/Hebbian-Robotics/so101) owns
[servo control and discovery](https://github.com/Hebbian-Robotics/so101/tree/main/runtime),
[calibration](https://github.com/Hebbian-Robotics/so101/tree/main/setup)
and robot models. The [RUA adapter](../../adapters/so101/src) maps that
driver to the controller's joint measurements, commands and guard operations.

The [hardware](profiles/so101.toml) and [simulator](profiles/so101-sim-only-no-real-arm.toml)
profiles share [control settings](profiles/so101-common.toml).
[Source setup](../../docs/install-from-source.md#prepare-the-checkout)
stages the [pinned models](assets.toml) in `model/`. The setup CLI has a
[separate version pin](cli.toml).
