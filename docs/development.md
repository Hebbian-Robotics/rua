# Development reference

Follow [source setup](install-from-source.md#prepare-the-checkout) for prerequisites
and [updating a checkout](install-from-source.md#updating-a-checkout) for restart
instructions.

## Validation details

### Static checks

See [Contributing](../CONTRIBUTING.md#code-quality) for routine local checks.
Use `uv run rua-dev check-architecture` to check Rust dependency boundaries.
For compiler feedback on a control-loop edit, run
`cargo check --locked -p hebbian-rua-controller`. For an HTTP edit, run
`cargo check --locked -p hebbian-rua-core`. The
[generated contract check](#generated-contracts-and-sdks) compares generated
artifacts with the committed files.

### Behavioral tests

Run `cargo test --locked -p hebbian-rua` for SDK unit, HTTP, and event-stream
tests. The tests that exercise the SDK and CLI against a real simulated
server live in the server's `sdk` test target. Run
`cargo test --locked -p hebbian-rua-server --test sdk` after asset setup.
Tests cover
[motion reservations](../controller/src/motion_authority.rs) and
[arm commands and recovery events](../controller/src/control_group/tests.rs).

Server integration tests also run the packed TypeScript SDK against a
deterministic server and camera. The installed-wheel check exercises the
installed SDK and client command tree. Set `RUA_WHEEL_TEST_SERVER` to the
absolute path of a separately built server to also connect the installed
controller to a simulated robot and check feedback from the installed CLI.
Use it when validating packaging or launch changes.

Run `cargo test --locked -p hebbian-rua-server --test integration database::`
to check database persistence across server restarts. SQLite runs by default.
To exercise PostgreSQL too, set `RUA_TEST_POSTGRES_URL` to a loopback test
server such as `postgresql://rua_test@127.0.0.1:5432/postgres?sslmode=disable`.
The test role needs `CREATEDB` to create and drop a temporary database.
Linux CI runs both backends. To exercise PostgreSQL history in a disposable
database, run the following command. It creates the history tables and writes
test data.

```sh
RUA_HISTORY_TEST_DATABASE_URL="$RUA_TEST_POSTGRES_URL" \
  cargo test --locked -p hebbian-rua-core --lib -- runtime::history:: --ignored
```

The optional SO-101 policy preview tests exercise the real model through ONNX
Runtime. Set `ORT_DYLIB_PATH` to a compatible runtime and place the private
checkpoint at `.cache/so101-policy-assets/policy.onnx`, then run:

```sh
cargo test --locked -p hebbian-rua-core --test integration -- preview:: --include-ignored
```

### Controller and plant adapters

For controller or plant changes, check each target independently. The
simulator needs only the portable controller. For host and embedded adapter
checks, see the [SO-101 integration](https://github.com/Hebbian-Robotics/so101/tree/main/rua).

```sh
cargo test --locked -p hebbian-rua-controller --no-default-features
cargo test --locked -p hebbian-rua-observation
cargo test --locked -p hebbian-rua-simulator
```

### CI and local feedback

Use ordinary Cargo commands for local edits. Leave `build.incremental` unset
so workspace code builds incrementally in development. For optional dependency
caching, configure `rustc-wrapper = "sccache"` under `[build]` in
`~/.cargo/config.toml` with sccache 0.21.0 or newer. Each checkout can use
its own `target/` directory. The [Cargo configuration](../.cargo/config.toml)
normalizes build paths for cache reuse. If you override `CARGO_TARGET_DIR`,
set `SCCACHE_BASEDIRS` to the same absolute path.

The [Check workflow](../.github/workflows/check.yml) and
[lane classifier](../.github/scripts/check_lanes.py) define CI coverage.
Rust dependency and architecture checks run in parallel with the Rust test
matrix. The required integration check enforces their result and the Windows
client result whenever selected.
Changes limited to the source-doc-lint installer, checksums or policy run the
comment check without building SDKs.
Python example dependency pins and lockfiles run through the Python lane.
Changes to robot example profiles also run Rust
and server integration tests because those tests read the profiles directly.
Changes limited to the Rust SDK or Python bindings run focused Rust checks on
both CI platforms. For other Rust pull requests limited to `src/**/*.rs` files
inside workspace packages, the [package selector](../.github/scripts/rust_packages.py)
runs all-feature Clippy and tests for changed packages and their transitive
dependents, including development and optional dependencies. Server tests also
need the SDK CLI. Changes to shared contracts, manifests, or files outside
package source directories keep the workspace checks. The separate feature
checks still run. Pushes that trigger the broad Rust lane, scheduled checks,
and manual runs retain workspace coverage. See `uv run rua-dev validate --help` for local lanes.

On Linux and macOS, Check keeps a [snapshot of Cargo inputs](../.github/scripts/restore_cargo_inputs.py)
with each cached target directory. Pushes and pull requests reuse timestamps
for unchanged crates so Cargo can reuse their builds. To investigate a suspected
stale build, run Check manually on the same ref. Manual and scheduled runs
keep fresh checkout timestamps while retaining the dependency cache.
Job summaries show how many input groups matched the previous snapshot.
If the server integration runner has no local server binary, pushes and pull
requests can reuse the server and rotary driver tested together on `main`.
The cache requires matching Cargo inputs and build configuration. Restored
binaries stay outside `target/`. A cache miss, a manual run, or a scheduled
check uses the normal Cargo build.

On `main`, the Rust matrix reports usage across the whole cache volume.
Above 90 GiB, it clears workspace build products after testing and reports
the remaining usage. This leaves room for growth before the 100 GiB snapshot
limit while preserving compiled dependencies.

The server and full lanes build the server once and run Python server tests
with four workers. The full lane includes TypeScript integration tests and
requires `pnpm install --frozen-lockfile`. To run server tests directly, build
the server, set `HEBBIAN_RUA_SERVER` to its absolute path, and run
`uv run --no-sync pytest -m server -n 4`.

Run `uv run rua-dev test-rust` for the full Rust workspace. To focus on a package,
run `uv run rua-dev test-rust hebbian-rua-compiler`. It uses
[cargo-nextest](https://nexte.st/docs/installation/) for unit and integration
tests and Cargo for doctests. The server and full validation lanes use the same
command. Both runners default to eight test threads. On constrained machines,
set `NEXTEST_TEST_THREADS` for nextest and `RUST_TEST_THREADS` for Cargo.

To measure build feedback, warm the build, make a representative edit, and run
`cargo build --locked -p hebbian-rua-server --timings`. Open
`target/cargo-timings/cargo-timing.html` to see which crates recompiled and
where their compilation overlapped.

Host builds using `cargo build --release` or `cargo run --release` use ThinLTO,
as does the `python-extension` profile used to build Python wheels.
The Check workflow skips Rust optimization and LTO for the Python extension
and the CLI bundled in test wheels. Publish builds and tests optimized wheels.
Use the default Cargo development profile for edit-build-test loops. It
keeps incremental builds and skips link-time optimization across crates.

## Where job behavior lives

| Responsibility | Owner |
| --- | --- |
| Decode requests and translate typed outcomes to HTTP responses | [Job HTTP handlers](../server-core/src/server_api/job_http.rs) |
| Validate a job against arm targets and lower it into a typed plan | [Job compiler](../compiler/src/lib.rs) |
| Derive targets, assign compilation IDs and retain inspection files | [Artifact store](../server-core/src/runtime/compiled_jobs.rs) |
| Deduplicate request IDs, recover outcomes and resolve continuations | [Job submission](../server-core/src/runtime/submit.rs) |
| Serialize immediate commands and job admission for a controller group | [Admission queue](../server-core/src/runtime/admission.rs) |
| Reserve arms, admit steps, and settle a cancellation | [Job executor](../server-core/src/runtime/executor.rs) |
| Persist acceptance, controller receipts, and terminal outcomes for recovery | [Job history](../server-core/src/runtime/history.rs) |
| Define the public job state machine | [Job contracts](../contracts/src/execution/job.rs) |

See [durable job runs](reference.md#durable-job-runs) for the public contract.
Keep the following invariants when changing the runtime or an SDK:

- A retry with the same request ID and payload observes the original job.
  Only a fresh request ID can start new physical work.
- Every submission acknowledges durable acceptance. Observe job status for
  controller progress and wait for the terminal result separately.
- The runtime persists `preparing` before acknowledging acceptance,
  `dispatch_intent` before controller handoff, and `running` once it records
  controller receipts. A recovered `preparing` step never crossed the dispatch
  boundary. A recovered `dispatch_intent` or `running` step may have acted.
- A busy arm causes admission to fail. A multi-arm step acquires authority and
  admits its participating arms together.
- `canceling` means the server has accepted a cancellation request.
  `canceled` means the controller confirmed the stop. Maintain the job's arm
  reservations until the stop settles or the old execution is fenced.
- An active checkpoint from a previous server instance can contain incomplete
  controller evidence. Preserve its per-arm receipts and report uncertainty.
  A continuation compiles a new program and records its parent’s attempted
  boundary. Continuing an uncertain run requires current revisions for every
  arm in the new program.

The compiler takes a job and a map of arm targets. It returns a plan or
diagnostics. Keep clocks, storage, live feedback and controller access in
the runtime. Test the compiler with only its own features enabled.

```sh
cargo test --locked -p hebbian-rua-compiler
```

Exercise the [job runtime](../server-core/src/runtime/mod.rs) with a simulated
controller and SQLite history, with the HTTP adapter disabled.

```sh
cargo test --locked -p hebbian-rua-core --no-default-features --test integration job_runtime
```

With the server binary and SDK built, run the two-arm restart test.

```sh
uv run --no-sync pytest tests/test_sdk_command_recovery.py
```

The suite checks lost replies, restarts before acceptance, blocked dispatch
and recovery of both arms by the original ID without new motion. It uses
SQLite by default. For [PostgreSQL history](recording.md#postgres-run-history),
run the two-arm test with `RUA_HISTORY_DATABASE_URL` and a temporary
`RUA_HISTORY_NAMESPACE`.

## Generated contracts and SDKs

The [contracts crate](../contracts/src/lib.rs) re-exports the same names for
SDKs and the schema generators. Each feature adds to the previous layer.

| Cargo features on `hebbian-rua-contracts` | Contracts added |
| --- | --- |
| No default features | [Controller commands, configuration and feedback](../contracts/src/controller/mod.rs) |
| `execution` | [Job programs, plans, submissions and outcomes](../contracts/src/execution/mod.rs) |
| `server` | [Server API, configuration management and telemetry](../contracts/src/server/mod.rs) |
| `agent-tools` (default) | [Model-facing tools, output fields and unit conversion](../contracts/src/agent.rs) |

Cargo combines features across workspace members. Run
`uv run rua-dev check-architecture` to check the compiler, controller, server
and SDK dependency graphs separately. The compiler only needs the execution
contracts and orientation math. The server loads the tool catalog for its
MCP endpoint. The controller receives prepared actions.

Edit the owning Rust types or the [server route table](../server-schema/src/lib.rs),
then regenerate the schemas and SDKs from the repository root. The generator
builds the schema emitter without launching a server:

```sh
uv run rua-dev contracts
```

Use `--targets python` or `--targets python rust` for a partial run. Before
merging a shared wire change, regenerate all affected SDKs and review hand-written
adapters and callers, including reservation and retry behavior.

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

After a Cargo refresh, check `cargo tree --locked -p rua-media -d` for
multiple versions of `livekit-protocol`. The pinned LiveKit SDK exchanges protocol
types with its helper crates. If a helper update pulls in a different protocol
version, use `cargo update -p <crate> --precise <version>` to keep the helpers
aligned with the SDK and run the media tests.

For dependencies we maintain, make and validate generic fixes upstream before
changing manifest versions or Git revisions and refreshing the corresponding locks.
For recording changes, check the [native dependencies](../rua-media/Cargo.toml)
and `Cargo.lock` or the [browser dependencies](../package.json) and `pnpm-lock.yaml`.
Keep private calibration, credentials, configuration, and recordings local.

### SO-101 dependency

Pin the [controller](../controller/Cargo.toml), [server](../server/Cargo.toml),
[firmware](../firmware/esp32/Cargo.toml)
and [asset manifest](../robots/so101/assets.toml) to one SO-101 commit.
Refresh both Cargo locks and the checksums for changed profiles and models.
Run `uv run rua-dev setup` before testing the server, simulation and firmware.
