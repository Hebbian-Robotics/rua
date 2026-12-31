# ESP32-S3 cloud controller

This firmware runs one server-assigned SO-101 arm. The device connects to a
remote RUA controller listener over HTTPS, reads the assigned configuration
and calibration from a manifest, downloads and verifies the model by digest,
and reports live feedback. RUA's shared controller handles
command admission, motor checks, motion, and in-loop protective trips.

| Shared with the Unix controller | ESP32-S3 firmware |
| --- | --- |
| Tonic gRPC, Rustls, pairing, assignment download, and stream framing | Wi-Fi, SNTP, device trust roots, and ring TLS provider |
| Controller session, readiness, command handling, and feedback | First-boot USB setup and NVS credential storage |
| SO-101 configuration, servo driver, motion loop, and protective checks | Half-duplex UART and the flash volume for model assets |

The controller firmware uses 16 MiB flash and 8 MiB octal PSRAM.
It accepts one Feetech arm per listener and assignments up to 6 MiB.
The independent Unix guard, learned policy inference, and local trace spool
are unavailable on this target. After a connection loss the firmware stops
issuing setpoints. Powered servos can hold their last goal. Remove arm power if
needed, then restart the board with motor torque off. Enable the arm again
from RUA after it reports healthy disabled feedback.

## Build and flash

Install the [latest ESP Rust toolchain](https://github.com/esp-rs/rust-build/releases/latest),
ESP-IDF 5.5, `ldproxy`, `protoc`, and `espflash`.
Export the ESP-IDF environment so `xtensa-esp32s3-elf-gcc` is on the path.
Build from this directory and flash with the app and data partition table.

```sh
cargo +esp build --release --locked
espflash flash --flash-size 16mb --partition-table partitions.csv --monitor \
  target/xtensa-esp32s3-espidf/release/hebbian-rua-esp32
```

For a Seeed Studio XIAO ESP32-S3 with 16 MiB of flash and 8 MiB of octal PSRAM,
add `--features xiao-esp32s3` to the build command to enable its onboard user
LED on GPIO21. The LED blinks slowly while waiting for USB setup, blinks
faster while connecting, and stays solid during the controller session. It
turns off when the session ends. Check the USB console for startup or
connection errors. The LED reports the controller connection independently of
motor torque.

UART1 runs at 1 Mbaud. Use a 3.3 V logic-compatible half-duplex adapter for the
SO-101 TTL servo bus, with direction control matching ESP-IDF's half-duplex RTS.

| ESP32-S3 pin | Adapter connection |
| --- | --- |
| GPIO5 | Transmit data input |
| GPIO6 | Receive data output |
| GPIO7 | Direction control |
| GND | Signal ground |

Supply the arm from its own power source.

## Enroll

Configure a remote controller listener with one calibrated SO-101 arm and issue
a pairing code using the [remote controller setup](../../docs/controller.md).
On the first boot, send one JSON line over USB Serial/JTAG. Use a serial
terminal that supports typing and sends a newline.

```json
{"ssid":"your-network","password":"your-password","endpoint":"https://controller.example.com:8793","pairing_code":"00000000-0000-0000-0000-000000000000"}
```

Use a publicly trusted TLS certificate on the listener. A controller
`credential` may be supplied in place of `pairing_code`. The Wi-Fi details and
controller credential persist in NVS. The firmware does not configure flash
encryption. Erase the NVS partition before transferring a provisioned board
or to repeat enrollment.

Unix uses AWS-LC for hybrid post-quantum TLS. The ESP32 build uses ring
because AWS-LC cannot compile for Xtensa. The listener accepts classical
TLS peers, so both platforms use the same controller protocol.
