# Robot server core

The Rust server and supporting crates provide robot control and the server API.
See [getting started](../docs/getting-started.md) for setup, or [connect your simulator](../docs/simulators.md).

Each controller group owns a [job runtime](src/runtime/mod.rs). The
[HTTP adapter](src/server_api/mod.rs) submits jobs and immediate commands
to that runtime. Management checks the same runtime for outstanding work
before replacing a controller assignment.

| Build | Includes |
| --- | --- |
| No default features | Portable arm loop, motion checks, controller messages and the `Plant` interface |
| `host` | Portable code plus the job runtime, Unix guard and learned policy execution |
| `http` (default) | Host code plus HTTP routes, event streams and recording access |

The [controller crate](../controller/Cargo.toml) owns the motor loop and
controller transport. Firmware and the cloud connection crate depend on it directly.
The server resolves [profiles](../server/src/profile/mod.rs) and selects the
[SO-101](../adapters/so101/src/lib.rs) or [simulator](../adapters/simulator/src/lib.rs)
adapter. The job runtime has no device dependencies.

A controller runner supplies a `Plant` and connects its transport to the loop
through `ControllerEndpoint`. See [job development](../docs/development.md#where-job-behavior-lives)
for the runtime checks.

Run the shared controller tests without host services with
`cargo test --locked -p hebbian-rua-controller --no-default-features`.
