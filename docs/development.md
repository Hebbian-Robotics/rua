# Development reference

See [Contributing](../CONTRIBUTING.md) for local checks and
[updating a checkout](install-from-source.md#updating-a-checkout) for build and
restart instructions.

## Validation details

The [Check workflow](../.github/workflows/check.yml) runs on Namespace. Pull
requests and pushes to `main` select checks by changed path. Scheduled and
manual runs execute the full suite, as do runs with an unavailable change
range. Pull requests can reuse
[Cache Volumes](https://namespace.so/docs/solutions/github-actions/caching), and
only `main` can persist cache updates. The required `integration` check waits for
the selected station, generated-contract, and installed-wheel jobs. A
viewer-only change runs the live viewer tests against a simulated station.
The station and wheel jobs maintain separate cache volumes so either can
persist updates when it runs alone.

Station tests exercise the packed TypeScript SDK against a deterministic
station and camera. The wheel check verifies the assembled distribution's
installed commands, assets, SDK, and simulator socket. The check workflow uses
the fast Python extension settings and disables release link-time optimization
for the CI wheel. Publishing uses the production profiles.

Run `cargo test --locked -p hebbian-rua` for SDK unit, HTTP, and event-stream
tests. The tests that exercise the SDK and CLI against a real simulated
station live in the station's `sdk` test target. Run
`cargo test --locked -p hebbian-rua-server --test sdk` after asset setup. Changes
limited to the Rust SDK or Python bindings run these focused Rust checks on
both CI platforms.

For a control-loop or station HTTP edit inside `server-core`, use
`cargo check --locked -p hebbian-rua-core` for compiler feedback. To measure
the edit-to-runnable-station cycle, warm the build, make a representative edit,
and run `cargo build --locked -p hebbian-rua-server --timings`. Open
`target/cargo-timings/cargo-timing.html` to see which crates recompiled and
where their compilation overlapped.

The server and full validation lanes build the station once and run their Python
server tests with four workers. The full lane includes TypeScript integration
tests and requires `pnpm install --frozen-lockfile`. For direct parallel pytest
runs, build the station first and set `HEBBIAN_RUA_SERVER` to its absolute path
so workers use the same binary; then run `uv run --no-sync pytest -m server -n 4`.
Rust tests default to eight threads; set `RUST_TEST_THREADS` to override that
default for constrained machines.

The optional SO-101 policy preview tests exercise the real model through ONNX
Runtime. Set `ORT_DYLIB_PATH` to a compatible runtime and place the private
checkpoint at `.cache/so101-policy-assets/policy.onnx`, then run:

```sh
cargo test --locked -p hebbian-rua-core --test preview -- --include-ignored
```

## Generated contracts and SDKs

Edit the owning Rust types or the [station route table](../station-schema/src/lib.rs),
then regenerate the schemas and SDKs from the repository root. The generator
builds the schema emitter without launching a station:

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
and the three-day release delay in uv and pnpm.

```sh
uv lock --upgrade
uv lock --upgrade --project examples/python
uv lock --upgrade --project examples/mujoco_sim
pnpm update --recursive --include-workspace-root --lockfile-only
cargo update
```

Change exact manifest versions or Git revisions before refreshing their locks.
See [Contributing](../CONTRIBUTING.md#making-a-change) for dependencies we maintain.

### SO-101 dependency

Update the [hardware runtime pin](../server-core/Cargo.toml), refresh `Cargo.lock`,
and run the affected station tests. To update robot models, change the revision
and checksums in [the asset manifest](../robots/so101-assets.toml), run
`uv run rua-dev setup`, and check the affected profiles and geometry.

## SO-101 reachability sweep

With the pinned robot assets installed, run the planner benchmark:

```sh
RUA_REACH_SWEEP_OUTPUT=/tmp/rua-reach.jsonl \
  cargo test -p hebbian-rua-core --lib reachability_sweep -- --ignored
```

Use the same fixtures and seeds when comparing revisions. The
[benchmark source](../server-core/src/planning/tests/reach_sweep.rs) defines the
replay controls and contains the companion `impossible_pose_latency` benchmark.
