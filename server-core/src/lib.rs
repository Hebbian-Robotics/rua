#![deny(clippy::wildcard_enum_match_arm)]

pub use hebbian_rua_controller::*;

#[cfg(feature = "host")]
pub mod runtime;
#[cfg(feature = "http")]
pub mod server_api;

#[cfg(all(test, feature = "host"))]
const TEST_CONTROLLER_CONFIG: &str =
    include_str!("../../controller/tests/support/minimal_controller.json");
