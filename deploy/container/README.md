# Build a RUA container image

Build on Ubuntu 24.04 on the architecture where the image will run. Install
Docker with BuildKit, [uv and Rust](../../docs/install-from-source.md#prepare-the-checkout),
and the Linux build dependencies from the
[Linux release workflow](../../.github/workflows/publish.yml). The build
uses Clang 21 by default.

From the checkout, run:

```sh
deploy/container/build-image.sh rua:local
docker run --rm rua:local --help
```

The script compiles the server and media companion before packaging them
with the SO-101 profiles and robot assets. It labels the image with the source
commit. The image runs as UID and GID 1000 and starts `hebbian-rua-server serve`.
That server can launch local controllers or accept remote controllers,
depending on its [configuration](../../docs/controller.md#configuring-the-server).
The same server executable provides the `controller` subcommand.

For repeated builds, keep the Cargo target directory between builds or set
`CARGO_TARGET_DIR` to a persistent location. Keep the uv and Cargo dependency
caches as well. The script reports compilation and image assembly times
separately.
