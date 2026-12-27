# Contributing

Follow [source setup](docs/install-from-source.md#prepare-the-checkout). Run
`uv run rua-dev validate --help` to choose checks for the affected component.

## Making a change

See [component ownership](docs/architecture.md#components) and the
[development reference](docs/development.md) for focused checks, shared
contracts, and dependency updates.

## Code quality

Run the checks for the components you change. Install
[source-doc-lint](tooling/source-doc-lint/README.md) for source changes.
Use the [validation lanes](docs/development.md#validation-details) for broader
checks. Report which behavior you verified on hardware, in simulation, or at
another boundary.

### Documentation

The root README explains what RUA does and shows it in use. It's fine to
repeat those ideas and examples in the guides. Keep detailed procedures in
one task guide and link to it from other pages and skills. Keep agent-specific
decisions in the skill. Repeat prerequisites and safety instructions where
needed. Use command help and generated contracts for flags and wire details.

Update affected guides in the same pull request as the behavior. Remove
obsolete steps, fix incoming links and run the examples you change. For
robot tool arguments, put the tool name after the language on the opening
fence, as in `json tool=run_job`. The linter parses JSON blocks and checks
tagged examples against the [generated catalog](schemas/robot-tools.json).

```sh
pnpm lint:docs
pnpm lint:doc-links
```

### TypeScript

```sh
pnpm format
pnpm check
```

### Rust

Install the [media prerequisites](docs/install-from-source.md#build-the-media-companion) and the
Cargo tools pinned in the [Check workflow](.github/workflows/check.yml) for
workspace-wide validation, including [cargo-nextest](https://nexte.st/docs/installation/).
Use a focused Cargo test while iterating.

```sh
cargo fmt
cargo machete --with-metadata --skip-target-dir
uv run rua-dev check-architecture
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
uv run rua-dev test-rust
```

### Python

```sh
uv run ruff check --fix
uv run ruff format
uv run ty check
```

## Code style and philosophy

- Use descriptive names, explicit domain types, and exhaustive matching for
  known variants. Parse inputs at boundaries so downstream code can rely on
  validated types.
- Model recoverable unknown values explicitly and preserve the original input
  where it helps callers diagnose or recover.
- Share logic at the owning boundary and use comments for non-obvious decisions
  and constraints.
- Keep shared libraries reusable. Put application-specific policy and demo
  behavior in the application or example that uses it.
- When shared SDK behavior changes, check each affected SDK and document
  intentional differences. See the [SDK boundaries](docs/architecture.md#client-sdks).
- Test observable behavior using the narrowest boundary that proves it.
  When several guards can reject a request, use a passing control that differs
  only in the condition under test.
- Write expectations as literals derived from controlled inputs, never copied
  from the implementation's own output. A fixture that echoes request data
  back cannot prove the echoed content; compare against independently captured
  values instead.
- Do not byte-compare output across separate process invocations when it
  contains timing or identity fields; parse it and compare the stable contract.
- Exercise behavioral switches through the caller that selects them in
  production, not by choosing a private parameter value in the test.
- Fakes standing in for a real API must mirror its real routing shape: a
  missing route can mask the contract under test as a selection error.

## Robot integrations

Follow the [robot integration guide](robots/README.md#adding-a-model) to
publish an integration in your own repository or list it in the catalog.

Keep the adapter, profiles and models together, as in the
[SO-101 integration](https://github.com/Hebbian-Robotics/so101/tree/main/rua). For bundled integrations, pin
the upstream source and stage the profiles and models under `robots/<model>/`
during setup. Keep calibration and device paths in local configuration.
