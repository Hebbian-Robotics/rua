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
lockfiles. Check the planned tag with the tooling environment.

```bash
uv sync --locked --package rua-dev --no-dev --no-install-package hebbian-rua
uv run --no-sync rua-dev check-release-versions --tag "$release_tag"
```

[Regenerate and verify affected contracts](development.md#generated-contracts-and-sdks).
Before tagging, check the installation and quickstart examples against the
candidate. Remove instructions for retired workflows and run the
[documentation checks](../CONTRIBUTING.md#documentation).

The release-triggered [Publish](../.github/workflows/publish.yml) workflow builds
Linux x86-64 and ARM64 wheels (glibc 2.39+) and a macOS Apple Silicon wheel. It
checks clean installations, packs and smoke-tests
the npm tarball, and builds and verifies both crates together against a temporary
local registry before publishing. A manual run can verify a candidate before
the GitHub release is visible, but is not required.

Build verification runs on Namespace without publishing credentials. Manual runs on
`main` can update the release Cache Volumes for later builds.

## Check the deployed version

Published CLI binaries print the package version and full source commit with
`rua --version`. Use `rua version --json` for the `version` and `commit` fields.
Custom builds can set `RUA_BUILD_COMMIT` to the full checkout SHA when compiling.
Builds without that variable display `(local build)` and report a JSON commit of
`null`.

Run `rua version --server-only --json --server http://127.0.0.1:8792` to get
just the server's build metadata. The command succeeds even if the server has
no recorded commit. Omit `--json` for a human-readable version.

Run `rua version --check-server --server http://127.0.0.1:8792` to compare
the local CLI and server source commits. Add `--json` for machine-readable
output. The check exits with code 0 for matching commits, 1 for different
or unavailable commit metadata, and 3 if the server version cannot be fetched.

The server's `GET /version` endpoint returns the package version and commit.
Deployments that reuse compiled binaries can set `RUA_DEPLOYMENT_REVISION` to
the deployed image's source commit. Otherwise the endpoint uses the build-time
`RUA_BUILD_COMMIT` value, or returns `null` for the commit when it is unavailable.
The `binary_commit` field always reports the build-time value or `null`, regardless
of the deployment revision.


## Build artifacts from main

The [artifact workflow](../.github/workflows/build-artifacts.yml) runs
on pushes to `main`. It builds Linux x86-64 and ARM64 server and media bundles
and builds the CLI independently for both Linux architectures and Apple Silicon.
Publish reuses the standalone archive and its CLI-only wheel from the tagged
commit. The CLI-only wheel supplies the binary bundled into the Python release
wheel. If the artifacts are unavailable, Publish builds them from the tagged
source. Artifacts expire after seven days. To rebuild artifacts for the current
`main` commit, run the artifact workflow manually on `main`.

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

### Legacy server packages

After verifying clean client-only installs from each registry, yank
[PyPI releases](https://pypi.org/project/hebbian-rua/#history) 0.1.11 through
0.1.14. Their wheels bundle `hebbian-rua-server`. Check for any remaining
server images or release assets before retiring them. Preserve client-only
SDK packages and source tags.
