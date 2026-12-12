# Robot server core

This crate owns job execution and the optional HTTP adapter.
See [getting started](../docs/getting-started.md) for setup, or [connect your simulator](../docs/simulators.md).

Each controller group owns a [job runtime](src/runtime/mod.rs). The
[HTTP adapter](src/server_api/mod.rs) submits jobs and immediate commands
to that runtime. Management checks the same runtime for outstanding work
before replacing a controller assignment.

| Build | Includes |
| --- | --- |
| No default features | Job runtime, compilation storage, controller links and job history |
| `http` (default) | Runtime plus HTTP routes, event streams and recording access |

The [controller crate](../controller/Cargo.toml) owns the motor loop and
controller transport. Its `host` feature supplies the planner, the Unix guard
and learned policy execution. Firmware and the cloud connection crate use the
portable build directly.
The server resolves [profiles](../server/src/profile/mod.rs) and selects the
[SO-101](../adapters/so101/src/lib.rs) or [simulator](../adapters/simulator/src/lib.rs)
adapter. The job runtime has no device dependencies.

A controller runner supplies a `Plant` and connects its transport to the loop
through `ControllerEndpoint`. See [job development](../docs/development.md#where-job-behavior-lives)
for the runtime checks.

Run `cargo test --locked -p hebbian-rua-core --no-default-features` to exercise
the runtime without HTTP. Run
`cargo test --locked -p hebbian-rua-controller --no-default-features` for
the portable controller and its endpoint.
