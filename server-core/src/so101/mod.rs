#[cfg(feature = "host")]
pub mod calibration;
#[cfg(feature = "host")]
pub(crate) mod controller_config;
#[cfg(feature = "host")]
pub mod discovery;
#[cfg(feature = "host")]
pub mod driver;
#[cfg(feature = "host")]
pub mod policy;
#[cfg(feature = "host")]
pub mod registry;
#[cfg(feature = "host")]
pub mod settings;

#[cfg(feature = "host")]
pub(crate) use hebbian_so101::SO101_JOINT_NAMES;
mod plant;

pub use hebbian_so101::driver::{FeetechBus, SerialTransport};
pub use plant::open_uart_plant;
