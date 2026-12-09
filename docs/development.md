# Development reference

Follow [source setup](install-from-source.md#prepare-the-checkout) for prerequisites
and [updating a checkout](install-from-source.md#updating-a-checkout) for restart
instructions.

## Validation details

### Static checks

See [Contributing](../CONTRIBUTING.md#code-quality) for routine local checks.
Use `uv run rua-dev check-architecture` to check Rust dependency boundaries.
For compiler feedback on a control-loop or server HTTP edit, run
`cargo check --locked -p hebbian-rua-core`. The
[generated contract check](#generated-contracts-and-sdks) compares generated
artifacts with the committed files.

### Behavioral tests

Run `cargo test --locked -p hebbian-rua` for SDK unit, HTTP, and event-stream
tests. The tests that exercise the SDK and CLI against a real simulated
server live in the server's `sdk` test target. Run
`cargo test --locked -p hebbian-rua-server --test sdk` after asset setup.
Property tests generate sequences of
[lease interruptions](../server-core/src/lease.rs) and
[arm commands and recovery events](../server-core/src/arm/tests.rs).

Server integration tests also run the packed TypeScript SDK against a
deterministic server and camera. The installed-wheel check exercises the
assembled distribution's commands, assets, SDK, and simulator socket.
Use it when validating packaging or launch changes.

The optional SO-101 policy preview tests exercise the real model through ONNX
Runtime. Set `ORT_DYLIB_PATH` to a compatible runtime and place the private
checkpoint at `.cache/so101-policy-assets/policy.onnx`, then run:

```sh
cargo test --locked -p hebbian-rua-core --test preview -- --include-ignored
```

### CI and local feedback

The [Check workflow](../.github/workflows/check.yml) and
[lane classifier](../.github/scripts/check_lanes.py) define CI coverage.
Changes limited to the Rust SDK or Python bindings run focused Rust checks on
both CI platforms. See `uv run rua-dev validate --help` for local lanes.

The server and full lanes build the server once and run Python server tests
with four workers. The full lane includes TypeScript integration tests and
requires `pnpm install --frozen-lockfile`. To run server tests directly, build
the server, set `HEBBIAN_RUA_SERVER` to its absolute path, and run
`uv run --no-sync pytest -m server -n 4`. Rust tests default to eight threads.
Set `RUST_TEST_THREADS` for constrained machines.

To measure build feedback, warm the build, make a representative edit, and run
`cargo build --locked -p hebbian-rua-server --timings`. Open
`target/cargo-timings/cargo-timing.html` to see which crates recompiled and
where their compilation overlapped.

## Generated contracts and SDKs

Edit the owning Rust types or the [server route table](../server-schema/src/lib.rs),
then regenerate the schemas and SDKs from the repository root. The generator
builds the schema emitter without launching a server:

```sh
uv run rua-dev contracts
```

Use `--targets python` or `--targets python rust` for a partial run. Before
merging a shared wire change, regenerate all affected SDKs and review hand-written
adapters and callers, including lease requirements and retry behavior.

After committing the generated files, run `uv run rua-dev contracts --check`.
It regenerates the files in a scratch copy of the tree and compares the result
with the committed versions in Git HEAD. The working tree and the index are not
changed, so local or staged generated edits are left as they are and are not
checked. The [contracts generator](../tooling/rua_dev/contracts.py) owns the
output paths.

## Dependency refreshes

Refresh only the affected lockfiles. Preserve exact pins, compatibility bounds,
and the release-age settings in [uv](../pyproject.toml) and
[pnpm](../pnpm-workspace.yaml).

```sh
uv lock --upgrade
uv lock --upgrade --project examples/python
uv lock --upgrade --project examples/mujoco_sim
pnpm update --recursive --include-workspace-root --lockfile-only
cargo update
```

For dependencies we maintain, make and validate generic fixes upstream before
changing manifest versions or Git revisions and refreshing the corresponding locks.
Keep private calibration, credentials, configuration, and recordings local.

### SO-101 dependency

Update the [hardware runtime pin](../server-core/Cargo.toml), refresh `Cargo.lock`,
and run the affected server tests. To update robot models, change the revision
and checksums in [the asset manifest](../robots/so101/assets.toml), run
`uv run rua-dev setup`, and check the affected profiles and geometry.
