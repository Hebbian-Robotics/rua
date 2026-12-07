# SO-101

RUA supports powered joint and pose control for single-arm and bimanual
SO-101 setups. A single arm can also use a compatible
[learned pose policy](../../docs/hardware.md#learned-policies).

- [Hardware setup](../../docs/getting-started.md) and
  [calibration](../../docs/so101-calibration.md)
- [Bundled hardware profile](profiles/so101.toml) and
  [simulator profile](profiles/so101-sim-only-no-real-arm.toml)
- [Feetech adapter and SO-101 integration code](../../server-core/src/so101)
  and [CLI setup](../../server/src/so101.rs)
- [Model asset pins](assets.toml) and [SO-101 CLI pin](cli.toml)

Source setup places the pinned model assets in `model/`.
See [source setup](../../docs/install-from-source.md#prepare-the-checkout).
