# Robot server core

The Rust server and supporting crates provide robot control and the server API.
See [getting started](../docs/getting-started.md) for setup, or [connect your simulator](../docs/simulators.md).

The default `host` feature includes the HTTP API, profile resolution, Unix
guard, hardware discovery, and learned policy runtime. A controller runner can
depend on this crate with default features disabled. Both builds use the same
arm control loop, motion checks, and controller message types. A runner supplies
a `Plant` and connects its transport to the loop through `ControllerEndpoint`.

Run the shared controller tests without host services with
`cargo test --locked -p hebbian-rua-core --no-default-features`.
