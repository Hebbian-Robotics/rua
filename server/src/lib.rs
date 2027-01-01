extern crate self as hebbian_rua_server;

mod camera_proxy;
#[doc(hidden)]
pub mod child_process_group;
mod commands;
mod companion;
mod controller_backend;
pub use controller_backend::{Backend, discovery::HardwareDiscovery};
pub use hebbian_rua_controller::hardware::HardwareDriver;
pub use hebbian_rua_controller::policy;
pub mod controller_bootstrap;
mod controller_connection;
pub mod controller_grpc;
pub mod controller_pairing;
pub mod controller_process;
mod controller_setup;
pub mod controller_supervisor;
mod controller_trace_shipping;
mod controller_trace_upload;
mod database;
pub mod inventory;
pub use database::postgres::pool as postgres_pool;
mod host_identity;
mod media;
pub mod media_status;
pub mod profile;
pub mod recording;
mod run;
pub(crate) use run::enrollment;
pub mod run_telemetry;
mod serve;
pub use serve::RecordingArchiveStorage;
mod so101;
mod status;
mod telemetry;
mod timing;
mod tools;
pub mod web;
pub mod web_types;

#[cfg(target_os = "linux")]
pub use mimalloc::MiMalloc as ServerAllocator;

mod entrypoint;
pub mod workspace_catalog;
pub use entrypoint::{
    RecordingArchiveFactory, RecordingArchiveSelector, ServerExtensions, WorkspaceExtensions,
    WorkspaceSelector, WorkspaceStorage, run_controller_cli, run_server_cli,
};
