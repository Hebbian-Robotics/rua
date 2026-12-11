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

Keep each procedure in its task guide. Link to the relevant section from
quickstarts, READMEs, and skills. Keep prerequisites and safety instructions
where the user needs them, and keep agent-specific decisions in the skill.
Use command help and generated contracts for flags and wire details.

```sh
pnpm lint:doc-links
```

### TypeScript

```sh
pnpm format
pnpm check
```

### Rust

Install the [media prerequisites](docs/cameras.md#rua-configuration) and the
Cargo tools pinned in the [Check workflow](.github/workflows/check.yml) for
workspace-wide validation. Use a focused Cargo test while iterating.

```sh
cargo fmt
cargo machete --with-metadata --skip-target-dir
uv run rua-dev check-architecture
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace --all-features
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

## Robot integrations

Follow the [robot integration guide](robots/README.md#adding-a-model).
