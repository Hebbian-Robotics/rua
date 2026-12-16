use hebbian_contracts::{BoardSerial, HostIdentity};

// WHY: The board serial identifies the physical computer, unlike a hostname or an
// operating system install. A Raspberry Pi exposes it through the device tree,
// and older kernels only through /proc/cpuinfo.
pub(crate) fn local_host() -> HostIdentity {
    local_board_serial().map_or(HostIdentity::Unidentified, |serial| HostIdentity::Board {
        serial,
    })
}

pub(crate) fn local_board_serial() -> Option<BoardSerial> {
    let from_device_tree = std::fs::read("/sys/firmware/devicetree/base/serial-number")
        .ok()
        .map(|bytes| {
            String::from_utf8_lossy(&bytes)
                .trim_matches(char::from(0))
                .trim()
                .to_owned()
        });
    let from_cpuinfo = || {
        std::fs::read_to_string("/proc/cpuinfo")
            .ok()
            .and_then(|cpuinfo| {
                cpuinfo.lines().find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    (key.trim() == "Serial").then(|| value.trim().to_owned())
                })
            })
    };
    from_device_tree
        .into_iter()
        .chain(from_cpuinfo())
        .find_map(|raw| parse_board_serial(&raw))
}

pub(crate) fn parse_board_serial(raw: &str) -> Option<BoardSerial> {
    let lowered = raw.trim().to_ascii_lowercase();
    // WHY: Some kernels print the serial without leading zeros.
    let padded = format!("{lowered:0>16}");
    BoardSerial::try_from(padded).ok()
}

#[cfg(test)]
#[test]
fn board_serials_are_normalized_before_validation() {
    assert_eq!(
        parse_board_serial("100000003E2A9F1C").map(|serial| serial.to_string()),
        Some("100000003e2a9f1c".to_owned())
    );
    assert_eq!(
        parse_board_serial("3e2a9f1c").map(|serial| serial.to_string()),
        Some("000000003e2a9f1c".to_owned())
    );
    assert!(parse_board_serial("not-a-serial").is_none());
    assert!(parse_board_serial("00000000000000000000").is_none());
}
