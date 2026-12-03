# Camera integration

The media companion connects station cameras and SDK snapshots to the separate
[LiveKit camera tools](https://github.com/Hebbian-Robotics/livekit-cameras).
See [camera setup](../docs/cameras.md) for the web preview.

## Build and verification

See [camera setup](../docs/cameras.md#rua-configuration) for prerequisites and
build instructions. Recording additionally needs [FFmpeg](../docs/recording.md).

The station starts one media service. By default the service publishes native
cameras and reads snapshot frames from the LiveKit room. Start the station with
`--local-only-no-remote-cameras` to serve local snapshots without LiveKit.

Run `cargo test --locked -p livekit-cameras` to exercise synthetic video and telemetry
against a simulated station. Verify device access, encoding, reconnects, and live
playback with the intended camera and host.

## Choose a USB camera capture mode

Set `LIVEKIT_CAMERA_WIDTH`, `LIVEKIT_CAMERA_HEIGHT`, and
`LIVEKIT_CAMERA_FPS` in the station environment before starting it. For example,
set them to `640`, `480`, and `15` to request 640×480 at up to 15 fps. The media
companion logs the camera mode it actually opened. The capture worker skips
surplus frames before decoding when the camera delivers frames faster than the
configured rate. These settings apply to the station's native USB cameras.

## Compare native publishing codecs

Set `LIVEKIT_CAMERA_CODEC=h264` before starting the station to request H.264
instead of the default VP8. Set `LIVEKIT_CAMERA_DIAGNOSTICS=true` to report
publishing statistics every five seconds; omit it for normal operation. These
variables apply to native USB publishers, not phone cameras or simulation views.
The media child inherits them from the station environment.

The publisher reports its negotiated codec and encoder once, even with diagnostics
off. H.264 is a request, not a guarantee of hardware encoding. Compare the same
camera setup under similar load and inspect the actual encoder and mean encoding
time. Submission age measures host receipt to WebRTC submission, not the complete
camera-to-display delay. A running station must restart to use changed variables;
follow the [hardware restart precautions](../docs/hardware.md) for a physical arm.

When invoking `hebbian-rua-media serve` directly, the equivalent flags are
`--video-codec h264 --camera-diagnostics`. The implementation and measurement
limitations are documented in the [native publisher guide](https://github.com/Hebbian-Robotics/livekit-cameras/blob/main/native/publisher/README.md#codec-selection-and-diagnostics).

## Integration code

| Concern | Source |
| --- | --- |
| Child process shutdown | [Process group ownership](../station/src/child_process_group.rs) |
| Service behavior | [Media supervision](../station/src/media.rs), [recording sessions](../station/src/recording.rs) |
| Snapshot routes, camera names and expiry | [Snapshots](../livekit-cameras/src/snapshots.rs) |
| Station telemetry, MCAP topic mapping and resume | [Station stream adapter](src/recorder/station_telemetry.rs) |
| Video channels and archive layout | [Recorder output](../livekit-cameras/src/recorder/video_output.rs), [archive](../livekit-cameras/src/recorder/archive.rs) |
| Presentation and playback | [Recording library](../recordings/src/library.rs) |
