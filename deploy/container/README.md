# Build a RUA container image

Build the server image from a source checkout.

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

On ephemeral Linux runners using Docker's default builder, persist two
absolute paths between builds. Set `RUA_RUNTIME_BASE_CACHE` to the archive
directory and `RUA_RUNTIME_BASE_DIGEST_DIR` to a separate trusted directory
for SHA-256 digests. The build user must own the digest directory. Group and
other users must have no write access. Only trusted builds may restore it.
Do not share that directory with untrusted jobs. Anyone who can replace
both files can change the resulting image.

The script checks a private copy of the archive before loading it. A missing
or mismatched digest triggers a rebuild. Both files are keyed by architecture
and Dockerfile digest. The base contains FFmpeg and runtime libraries. The
final stage checks the encoder and adds the current binaries, assets and
notices. If either variable is unset, Docker uses its normal layer cache.

## Run the server

The [native CLI](../../docs/getting-started.md) is the default for local setup.
Use this image when you want to deploy the server as a container in the cloud
or on a local Linux machine. For a physical arm, run the RUA controller
natively on the machine connected to
the servo board by USB. Configure the server to accept that remote controller,
even when both processes are on one laptop. See
[configuring the server and controller](../../docs/controller.md#configuring-the-server).

The [image](Dockerfile) starts the server. Mount static settings at
`/etc/rua/server.json` or pass `--config` with a different path. Set
[`RUA_DATABASE_URL`](../../docs/install-from-source.md#choose-the-server-database)
to a SQLite file on a persistent volume or a PostgreSQL database. For an
empty fleet, [enable management](../../docs/controller-configuration.md#enable-local-configuration-management)
and register controllers with `rua operator controllers apply`.

For a simulator or stand-in, use `docker exec` in a second terminal to run
the [printed controller command](../../docs/controller.md#start-a-controller-on-the-server-host)
inside the same container. For example, with a container named `rua-demo`,
controller `main` and `--work-directory /tmp/rua-server`, run

```sh
docker exec rua-demo /opt/rua/bin/hebbian-rua-server controller \
  --connection-file /tmp/rua-server/controllers/main/controller.connection
```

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

## Image contents and updates

The build script exports OCI layers with Zstandard compression and fixed
timestamps. Use Docker with the containerd image store and a registry that
supports Zstandard layers. Use the image revision label to identify the
source commit. File timestamps and the image creation time are normalized.

The runtime has no shell or package manager. Run the media companion and
the recorder's FFmpeg directly.

```sh
docker run --rm --entrypoint hebbian-rua-media rua:local camera-devices
docker run --rm --entrypoint ffmpeg rua:local -version
```

FFmpeg handles the recorder's raw I420 input, rotation, H.264 encoding and
NUT pipes. The VAAPI probe needs a compatible device and driver. Software
encoding uses libx264. Use a separate full FFmpeg installation for playback,
conversion or inspection with ffprobe.

For security updates, review the Ubuntu image digest, `UBUNTU_SNAPSHOT` and
the FFmpeg source version in the [Dockerfile](Dockerfile) together. The
snapshot selects the FFmpeg compiler, source and additional runtime packages.
Only the certificates used to reach the snapshot come from the regular Ubuntu
archive. Rebuild with fresh build caches on both architectures and verify
startup, camera capture and recording.
The image includes the library versions in `/usr/share/rua-packages.txt` and
FFmpeg license information in `/usr/share/doc/ffmpeg`.

To export the FFmpeg source archives and Ubuntu patches, run this from
the same checkout. Keep them with the build instructions when distributing
the image.

```sh
docker build --target ffmpeg-source --build-arg SOURCE_DATE_EPOCH=0 \
  --output type=local,dest=ffmpeg-source - < deploy/container/Dockerfile
```
