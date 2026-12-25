//! Where the CLI keeps its files on this computer.

use std::path::PathBuf;

use hebbian_rua::{Error, Result};

/// The directory for the sign-in, the saved robot and the connections.
pub(super) fn configuration_directory() -> Result<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .map(|path| path.join("rua"))
        .ok_or_else(|| Error::Connection("RUA needs a home directory to store the sign-in".into()))
}
