use std::path::Path;

use anyhow::Context;
use hebbian_rua_core::config::ControllerConfig;

pub(crate) const DEFAULT_STAND_IN_LAG_SECONDS: f64 = 0.05;

pub(crate) fn load_config(path: &Path) -> anyhow::Result<ControllerConfig> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("Cannot read the config {}", path.display()))?;
    ControllerConfig::parse(&text).with_context(|| format!("Invalid config {}", path.display()))
}
