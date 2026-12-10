# syntax=docker/dockerfile:1
FROM ubuntu:24.04

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates ffmpeg libstdc++6 libturbojpeg libudev1 \
    && install -d -o 1000 -g 1000 /var/lib/rua \
    && rm -rf /var/lib/apt/lists/*

COPY --link notices/ /usr/share/doc/rua/
COPY --link robots/ /opt/rua/robots/
COPY --link --chmod=755 hebbian-rua-server /opt/rua/bin/hebbian-rua-server
COPY --link --chmod=755 hebbian-rua-media /opt/rua/bin/hebbian-rua-media
COPY --link --chmod=755 livekit-camera-capture /opt/rua/bin/livekit-camera-capture

WORKDIR /var/lib/rua
USER 1000:1000
ENTRYPOINT ["/opt/rua/bin/hebbian-rua-server", "serve", "--profile-directory", "/opt/rua/robots"]
CMD ["--config", "/etc/rua/server.json"]
