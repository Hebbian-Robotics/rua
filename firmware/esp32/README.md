# ESP32-S3 SO-101 UART bring-up

This firmware reads and prints the state registers for servo IDs 1 through 6
using the shared SO-101 driver. It sends no torque, configuration, or position
commands. USB Serial/JTAG carries the console output.

With the ESP Rust toolchain, `ldproxy`, and ESP-IDF build prerequisites
installed, build from this directory so Cargo picks up the target configuration.

```sh
cargo +esp build --release --locked
```

UART1 runs at 1 Mbaud. Connect it to a 3.3 V logic-compatible half-duplex
adapter for the SO-101's TTL servo bus. Use an adapter whose direction control
matches ESP-IDF's half-duplex RTS signal.

| ESP32-S3 pin | Adapter connection |
| --- | --- |
| GPIO5 | Transmit data input |
| GPIO6 | Receive data output |
| GPIO7 | Direction control |
| GND | Signal ground |

Supply the arm from its own power source. After flashing, open the USB
Serial/JTAG console and reset the board to query the bus again.
