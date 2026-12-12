#![deny(clippy::wildcard_enum_match_arm)]
pub mod action_step;
pub mod arm;
pub(crate) mod arm_requests;
#[cfg(feature = "host")]
mod compiler;
pub mod config;
#[cfg(feature = "host")]
pub mod control_link;
pub mod control_loop;
pub mod controller_bridge;
pub mod controller_endpoint;
#[cfg(feature = "host")]
pub mod controller_service;
pub mod controller_session;
pub mod controller_transport;
pub mod corner_path;
pub(crate) mod cycle;
pub(crate) mod gripper;
#[cfg(feature = "host")]
pub mod guard;
pub mod ik;
pub(crate) mod joint_limits;
pub mod kinematics;
pub(crate) mod limits;
#[cfg(feature = "host")]
pub mod motion_authority;
mod motion_guards;
pub(crate) mod motion_values;
pub(crate) mod numeric;
pub mod orientation;
#[cfg(feature = "host")]
pub mod planning;
pub mod plant;
pub mod policy;
#[cfg(feature = "host")]
pub mod preview;
#[cfg(feature = "host")]
pub mod profile;
pub(crate) mod reference_filter;
pub mod robot;
#[cfg(feature = "host")]
pub mod runtime;
pub mod self_collision;
#[cfg(feature = "http")]
pub mod server_api;
#[cfg(feature = "host")]
pub mod sim_plant;
pub mod so101;
pub(crate) mod surface_guard;
pub(crate) mod sync;
pub(crate) mod trace;

#[cfg(feature = "host")]
pub fn running_executable_for_child() -> std::io::Result<std::path::PathBuf> {
    // WHY: On Linux, the process image survives replacement of the on-disk binary.
    #[cfg(target_os = "linux")]
    {
        Ok(std::path::PathBuf::from("/proc/self/exe"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::env::current_exe()
    }
}
