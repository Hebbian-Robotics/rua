#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    reason = "This integration-test target may abort on failed setup or unexpected outcomes."
)]

#[path = "sdk/cli.rs"]
mod cli;
#[path = "sdk/client.rs"]
mod client;
#[path = "sdk/simulated_station.rs"]
mod simulated_station;
