# SO-101

Start with the [hardware quickstart](../../docs/getting-started.md) or
[MuJoCo](../../docs/simulation.md). Both support one or two arms. A single
arm can also use a compatible [learned pose policy](../../docs/so101-hardware.md#learned-policies).

The [SO-101 repository](https://github.com/Hebbian-Robotics/so101) contains the
[driver](https://github.com/Hebbian-Robotics/so101/tree/main/runtime),
[calibration tool](https://github.com/Hebbian-Robotics/so101/tree/main/setup) and
[RUA integration](https://github.com/Hebbian-Robotics/so101/tree/main/rua) with
[USB selection](https://github.com/Hebbian-Robotics/so101/blob/main/rua/src/selection.rs) and
[registered arm settings](https://github.com/Hebbian-Robotics/so101/blob/main/rua/src/registration.rs). The
[hardware](https://github.com/Hebbian-Robotics/so101/blob/main/rua/profiles/so101.toml) and
[simulator](https://github.com/Hebbian-Robotics/so101/blob/main/rua/profiles/so101-sim-only-no-real-arm.toml)
profiles share [control settings](https://github.com/Hebbian-Robotics/so101/blob/main/rua/profiles/so101-common.toml).

[Source setup](../../docs/install-from-source.md#prepare-the-checkout)
stages the pinned profiles and models. The setup CLI has a
[separate version pin](cli.toml).
