# Camera integration

The media companion connects server cameras and SDK snapshots to the separate
[LiveKit camera tools](https://github.com/Hebbian-Robotics/livekit-cameras).
See [camera setup](../docs/cameras.md) for the web preview.

## Build and verification

See [Build the media companion](../docs/install-from-source.md#build-the-media-companion)
for prerequisites and build instructions. Recording also needs [FFmpeg](../docs/recording.md#install-ffmpeg).

The server starts one media service. By default the service publishes native
cameras and reads snapshot frames from the LiveKit room. Start the server with
`--local-only-no-remote-cameras` to serve local snapshots without LiveKit.

Run `cargo test --locked -p rua-media` to exercise synthetic video and telemetry
against a simulated server. Verify device access, encoding, reconnects, and live
playback with the intended camera and host.

## Choose a USB camera capture mode

Set `LIVEKIT_CAMERA_WIDTH`, `LIVEKIT_CAMERA_HEIGHT`, and
`LIVEKIT_CAMERA_CAPTURE_FPS` to request a native mode. Set
`LIVEKIT_CAMERA_STREAM_FPS` to cap conversion and publishing. Both frame-rate
settings default to 15 fps and apply to native camera publishers. The media
companion logs the mode the camera opened. The capture worker drains that mode
and skips surplus frames before decoding.

For a 640×360 USB mode at 30 fps and an 8 fps stream, set these variables before
starting the server or running `cargo run --locked -p hebbian-rua-server -- camera publish`:

```sh
export LIVEKIT_CAMERA_WIDTH=640 LIVEKIT_CAMERA_HEIGHT=360
export LIVEKIT_CAMERA_CAPTURE_FPS=30 LIVEKIT_CAMERA_STREAM_FPS=8
```

## Compare native publishing codecs

Set `LIVEKIT_CAMERA_CODEC=h264` before starting the server to request H.264
instead of the default VP8. Set `LIVEKIT_CAMERA_DIAGNOSTICS=true` to report
publishing statistics every five seconds; omit it for normal operation. These
variables apply to native USB publishers, not phone cameras or simulation views.
The media child inherits them from the server environment.

The publisher reports its negotiated codec and encoder once, even with diagnostics
off. H.264 is a request, not a guarantee of hardware encoding. Compare the same
camera setup under similar load and inspect the actual encoder and mean encoding
time. Submission age measures host receipt to WebRTC submission, not the complete
camera-to-display delay. A running server must restart to use changed variables;
follow the [hardware restart precautions](../docs/so101-hardware.md) for a physical arm.

When invoking `hebbian-rua-media serve` directly, the equivalent flags are
`--video-codec h264 --camera-diagnostics`. The implementation and measurement
limitations are documented in the [native publisher guide](https://github.com/Hebbian-Robotics/livekit-cameras/blob/main/native/publisher/README.md#codec-selection-and-diagnostics).

## Export publisher health metrics

Set `LIVEKIT_CAMERA_METRICS_FILE` to a writable Prometheus textfile path
for a native publisher. It writes encoded and sent frames per second, frame
submission age, and sample time. Use one path per publisher process.

## Integration code

| Concern | Source |
| --- | --- |
| Child process shutdown | [Process group ownership](../server/src/child_process_group.rs) |
| Service behavior | [Media supervision](../server/src/media.rs), [recording sessions](../server/src/recording.rs) |
| Snapshot routes, camera names and expiry | [Snapshots](src/snapshots.rs) |
| Server telemetry, MCAP topic mapping and resume | [Server stream adapter](src/recorder/server_telemetry.rs) |
| Video channels and archive layout | [Recorder output](src/recorder/video_output.rs), [archive](src/recorder/archive.rs) |
| Recording lookup and byte ranges | [Recording library](../recordings/src/library.rs), [HTTP routes](../recordings/src/routes.rs) |
| Timeline and camera playback | [Recording timeline](../examples/typescript/viewer/src/recording-timeline.ts), [viewer](../examples/typescript/viewer/src/features/recordings/recordings-app.tsx) |
