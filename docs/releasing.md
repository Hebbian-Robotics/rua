# Release RUA

A release ties the Python distribution and both SDKs to one version and one
source commit. Public standalone archives contain the client CLI. Python wheels include the client and SDK. Self-hosters [build the runtime from source](install-from-source.md).

| Registry | Package | Purpose |
| --- | --- | --- |
| PyPI | `hebbian-rua` | Python SDK and CLI |
| npm | `hebbian-rua` | TypeScript SDK |
| crates.io | `hebbian-rua` | Rust SDK and CLI |
| crates.io | `hebbian-rua-contracts` | Shared server wire types, installed automatically by Cargo |
| GHCR | `ghcr.io/hebbian-robotics/rua-viewer` | Linux x86-64 example viewer container |

## Prepare and verify

Choose a new version for the wheel, SDKs, and container tags. Update the release package
manifests, the contracts dependency version in `sdk/Cargo.toml`, and the
lockfiles. Update documentation for changed behaviour in the same change.
Run `uv run --locked rua-dev check-release-versions --tag "$release_tag"`
with the planned tag. Regenerate and
verify affected contracts with `uv run --locked rua-dev contracts --check` after
committing the generated files.

The release-triggered [Publish](../.github/workflows/publish.yml) workflow builds
Linux x86-64 and ARM64 wheels (glibc 2.39+) and a macOS Apple Silicon wheel. It
checks clean installations, packs and smoke-tests
the npm tarball, and builds and verifies both crates together against a temporary
local registry before publishing. A manual run can verify a candidate before
the GitHub release is visible, but is not required.

Before the first publication, verify ownership of any existing package and
confirm the npm and crates.io accounts can create the new names. Build
verification runs on Namespace without publishing credentials. Manual runs on
`main` can update the release Cache Volumes for later builds.

## First SDK publication

1. Publish `hebbian-rua-contracts` from the verified source commit with
   `cargo publish --locked -p hebbian-rua-contracts`. Wait for the version to
   appear in the crates.io index.
2. Publish `hebbian-rua` from the same commit with
   `cargo publish --locked -p hebbian-rua`. Publish the tested SDK tarball from
   `rua-sdk-packages` to npm with `npm publish <tarball> --access public`.

Published CLI binaries print the package version and full source commit with
`rua --version`. Use `rua version --json` for the `version` and `commit` fields.
Custom builds can set `RUA_BUILD_COMMIT` to the full checkout SHA when compiling.
Builds without that variable display `(local build)` and report a JSON commit of
`null`.

The server's `GET /version` endpoint returns the package version and commit.
Deployments that reuse compiled binaries can set `RUA_DEPLOYMENT_REVISION` to
the deployed image's source commit. Otherwise the endpoint uses the build-time
`RUA_BUILD_COMMIT` value, or returns `null` for the commit when it is unavailable.
The `binary_commit` field always reports the build-time value or `null`, regardless
of the deployment revision.

## Configure Trusted Publishing

Register a GitHub Actions trusted publisher for each package. Use GitHub owner
`Hebbian-Robotics`, repository `rua`, and workflow filename `publish.yml` for
every registration.

| Registry | Packages | GitHub environment |
| --- | --- | --- |
| PyPI | `hebbian-rua` | `pypi` |
| npm | `hebbian-rua` | `sdk-release` |
| crates.io | `hebbian-rua`, `hebbian-rua-contracts` | `sdk-release` |

Enable direct publishing in the npm registration. See the
[PyPI](https://docs.pypi.org/trusted-publishers/adding-a-publisher/),
[npm](https://docs.npmjs.com/trusted-publishers), and
[crates.io](https://crates.io/docs/trusted-publishing) setup guides.

The registry upload jobs use GitHub-hosted runners. npm requires them for
Trusted Publishing, and
[PyPA recommends them for its publishing action](https://github.com/pypa/gh-action-pypi-publish#non-goals).

## Publish an approved release

Publish the GitHub release with the matching `v<version>` tag on the intended
release commit on `main`. The GitHub release is visible before its checks complete. After the build and installation checks pass, the workflow
publishes to PyPI, npm, and crates.io using short-lived GitHub Actions credentials.
It uploads the contracts crate before the Rust SDK and publishes the tested npm
tarball. Then it publishes the wheels to PyPI and attaches the packages and
checksums to the GitHub release. The example viewer image is published to GHCR.
Pushing a tag alone leaves the registries unchanged.

Registry writes happen independently. If a publish job fails, rerun it using
the same release commit. The SDK job checks each registry and skips versions
that are already live.
After publishing, install the exact release from each registry in a clean
project and verify the SDK imports, CLI help, and a connection to a separately built server.

The [Publish workflow](../.github/workflows/publish.yml) opens a pull request
to update the Python example pins and lockfiles after the wheel is available on
PyPI. The Python validation lane checks that both example pins agree.
The TypeScript examples use the checkout's [workspace SDK](../pnpm-workspace.yaml).
The release workflow starts the `Check` workflow on the generated pull request's
branch and enables squash auto-merge. Review and approve the pull request.
GitHub merges it once the required checks pass and the approval is in place.

After the first client-only release passes clean installation checks from each registry, inventory older artifacts by content. Yank PyPI versions containing the server, remove server-bearing GitHub release assets and withdraw old server container images. Preserve client-only SDK packages and source tags.
