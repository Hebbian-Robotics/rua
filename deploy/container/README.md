# Build a RUA container image

The release workflow publishes a Linux x86-64 server image tagged with the
RUA release version. Pull the image using the registry path
`ghcr.io/hebbian-robotics/rua-server:<release-tag>`. For the first release, set
the GHCR package visibility to public to enable anonymous pulls. You can
also build locally.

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

## Run the server

The [native CLI](../../docs/getting-started.md) is the default for local setup.
Use this image when you want to deploy the server as a container in the cloud
or on a local Linux machine. For a physical arm, run the RUA controller
natively on the machine connected to
the servo board by USB. Configure the server to accept that remote controller,
even when both processes are on one laptop. See
[configuring the server and controller](../../docs/controller.md#configuring-the-server).

The image includes the media companion and the SO-101 profiles and assets.
It runs as UID and GID 1000 and starts `hebbian-rua-server serve` with
`/etc/rua/server.json` by default. Mount your server configuration there or pass
an explicit `--config` path. For a local simulation, use a simulator or stand-in
controller in the [server configuration](../../docs/controller.md#configuring-the-server).

The HTTP and media APIs are unauthenticated. Keep their default loopback
listeners or protect them with an authenticated gateway on a trusted network.
See [deployment security](../../SECURITY.md#deployment-guidance).

The build labels the image with the source commit and installs license notices
under `/usr/share/doc/rua`. Mount persistent state owned by UID and GID 1000
when you need history and recordings to survive container replacement.

For repeated builds, keep the Cargo target directory between builds or set
`CARGO_TARGET_DIR` to a persistent location. Keep the uv and Cargo dependency
caches as well. The script reports compilation and image assembly times
separately.
