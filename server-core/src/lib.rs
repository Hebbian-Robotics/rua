#![deny(clippy::wildcard_enum_match_arm)]

pub mod runtime;
#[cfg(feature = "http")]
pub mod server_api;

#[cfg(test)]
const TEST_CONTROLLER_CONFIG: &str = include_str!("../tests/support/two_joint_config.json");
