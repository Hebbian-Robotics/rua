# syntax=docker/dockerfile:1
FROM ubuntu:24.04@sha256:b70dd3c4c01054b2d52f59986b17a9b070612a0a8eee1bc8a8dde885bd120e18 AS ubuntu

# Bootstrap TLS from the signed archive. Use the same dated snapshot for
# the FFmpeg toolchain, source and runtime libraries.
FROM ubuntu AS certificates
# hadolint ignore=DL3008
RUN apt-get update --error-on=any \
    && apt-get install -y --no-install-recommends ca-certificates

FROM ubuntu AS snapshot
ARG UBUNTU_SNAPSHOT=20261214T000000Z
COPY --from=certificates /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/
RUN printf 'deb https://snapshot.ubuntu.com/ubuntu/%s/ %s main universe\n' \
        "$UBUNTU_SNAPSHOT" noble "$UBUNTU_SNAPSHOT" noble-updates "$UBUNTU_SNAPSHOT" noble-security \
        > /etc/apt/sources.list \
    && mv /etc/apt/sources.list.d/ubuntu.sources /ubuntu.sources

FROM snapshot AS recorder
WORKDIR /build
# Only the base universe archive contains the pinned FFmpeg source.
RUN echo "deb-src https://snapshot.ubuntu.com/ubuntu/$UBUNTU_SNAPSHOT/ noble universe" \
        > /etc/apt/sources.list.d/ffmpeg.list \
    && apt-get update --error-on=any
# The snapshot pins build dependencies. Extract the VAAPI headers and linker
# symlinks separately to avoid installing X11, Mesa and LLVM for a DRM build.
# hadolint ignore=DL3008
RUN apt-get install -y --no-install-recommends \
        dpkg-dev gcc libc6-dev libdrm-dev libva-drm2 libx264-dev make nasm pkg-config \
    && apt-get download libva-dev \
    && dpkg-deb --extract libva-dev_*.deb / \
    && apt-get source ffmpeg=7:6.1.1-3ubuntu5

# The recorder pipes raw I420 in and H.264 out through NUT. Keep the VAAPI
# probe and CPU fallback without pulling in desktop playback dependencies.
WORKDIR /build/ffmpeg-6.1.1
RUN ./configure --disable-autodetect --disable-everything --disable-network \
        --disable-doc --disable-debug --disable-ffplay --disable-ffprobe \
        --enable-gpl --enable-libx264 --enable-vaapi --enable-libdrm \
        --enable-protocol=pipe --enable-indev=lavfi --enable-demuxer=nut \
        --enable-decoder=rawvideo,wrapped_avframe --enable-encoder=libx264,h264_vaapi,wrapped_avframe \
        --enable-filter=color,format,hwupload,scale,transpose --enable-bsf=dump_extradata \
        --enable-muxer=nut,null \
    && make -j"$(nproc)" ffmpeg

# Export the exact upstream archives and Ubuntu patches separately.
FROM scratch AS ffmpeg-source
COPY --from=recorder /build/ffmpeg_* /

FROM snapshot AS libraries
# The snapshot pins all transitive dependencies.
# hadolint ignore=DL3008
RUN apt-get update --error-on=any \
    && apt-get install -y --no-install-recommends ca-certificates libturbojpeg libva-drm2 libx264-164 \
    && install -d -o 1000 -g 1000 /var/lib/rua \
    && rm -rf /var/lib/apt/lists/*

# Keep the architecture-specific loader and SONAME symlinks from Ubuntu.
# TurboJPEG and udev can be loaded at runtime, outside the ELF dependencies.
RUN set -eu; \
    set -- libc6 libgcc-s1 libstdc++6 libturbojpeg libudev1 libcap2 libdrm2 libva2 libva-drm2 libx264-164; \
    mkdir /runtime; \
    dpkg-query -L "$@" > /packages; \
    sed -nE '\|^/usr/lib(64)?/([^/]+-linux-gnu/)?[^/]+\.so\.[0-9.]+$|p' /packages > /libraries; \
    xargs cp -a --parents -t /runtime < /libraries; \
    cp -a --parents /lib /etc/passwd /etc/group /etc/nsswitch.conf /etc/ssl/certs/ca-certificates.crt \
        /usr/share/common-licenses /usr/share/libdrm /var/lib/rua /runtime; \
    if [ -L /lib64 ]; then cp -a /lib64 /runtime/; fi; \
    install -d -m 1777 /runtime/tmp; \
    dpkg-query -W "$@" libdrm-common ca-certificates > /runtime/usr/share/rua-packages.txt; \
    for package in "$@" libdrm-common ca-certificates; do \
        cp -L --parents "/usr/share/doc/$package/copyright" /runtime; \
    done

# The tracked and pinned robot models share meshes. Preserve both paths.
FROM ubuntu AS assets
COPY robots/ /opt/rua/robots/
RUN hardlink --ignore-time /opt/rua/robots

FROM scratch AS runtime-base
COPY --from=libraries /runtime/ /
WORKDIR /var/lib/rua
USER 1000:1000
ENV HOME=/var/lib/rua PATH=/opt/rua/bin:/usr/local/bin
COPY --link --from=recorder /build/ffmpeg-*/ffmpeg /usr/local/bin/ffmpeg
COPY --link --from=recorder /build/ffmpeg-*/COPYING.GPLv2 /usr/share/doc/ffmpeg/COPYING.GPLv2
COPY --link --from=recorder /build/ffmpeg-*/debian/copyright /usr/share/doc/ffmpeg/copyright

FROM runtime-base
# Exercise the runtime loader, H.264 encoder and keyframe filter before adding RUA.
RUN ["/usr/local/bin/ffmpeg", "-v", "error", "-f", "lavfi", "-i", "color=size=64x64:rate=1", \
     "-frames:v", "1", "-c:v", "libx264", "-bsf:v", "dump_extra=freq=keyframe", "-f", "null", "-"]
COPY --link notices/ /usr/share/doc/rua/
COPY --link --from=assets /opt/ /opt/
COPY --link --chmod=755 hebbian-rua-media /opt/rua/bin/hebbian-rua-media
RUN ["/opt/rua/bin/hebbian-rua-media", "--help"]
COPY --link --chmod=755 hebbian-rua-server /opt/rua/bin/hebbian-rua-server
RUN ["/opt/rua/bin/hebbian-rua-server", "serve", "--help"]

ARG RUA_DEPLOYMENT_REVISION
ENV RUA_DEPLOYMENT_REVISION=$RUA_DEPLOYMENT_REVISION

ENTRYPOINT ["/opt/rua/bin/hebbian-rua-server", "serve", "--profile-directory", "/opt/rua/robots"]
CMD ["--config", "/etc/rua/server.json"]
