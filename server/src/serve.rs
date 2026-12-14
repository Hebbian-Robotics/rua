mod configuration;

pub(crate) use configuration::{ConfigurationDenial, check_setup};

use std::collections::BTreeMap;
use std::fs::{DirBuilder, File, OpenOptions, Permissions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::Context;
use hebbian_rua_controller::config::{ControllerConfig, ControllerConfigInput};
use hebbian_rua_server::web::WebSettings;

use crate::commands::ServeArguments;
use crate::controller_setup::ConfiguredArm;

const SIMULATOR_ARMS_FILE: &str = ".simulator-arms.json";

enum WorkDirectory {
    Temporary(tempfile::TempDir),
    Requested { path: PathBuf, lock: File },
}

impl WorkDirectory {
    fn open(requested: Option<PathBuf>) -> anyhow::Result<Self> {
        let Some(path) = requested else {
            // CONSTRAINT: A platform's temporary directory can use most of the Unix socket path limit.
            let directory = tempfile::Builder::new()
                .prefix("hebbian-")
                .permissions(Permissions::from_mode(0o700))
                .tempdir_in("/tmp")
                .context("Cannot create a server work directory in /tmp")?;
            return Ok(Self::Temporary(directory));
        };
        DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&path)
            .with_context(|| format!("Cannot create work directory {}", path.display()))?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(path.join(".server-lock"))
            .with_context(|| format!("Cannot open the server lock in {}", path.display()))?;
        lock.try_lock()
            .with_context(|| format!("Cannot lock work directory {}", path.display()))?;
        Ok(Self::Requested { path, lock })
    }

    fn path(&self) -> &Path {
        match self {
            Self::Temporary(directory) => directory.path(),
            Self::Requested { path, .. } => path,
        }
    }
}

impl Drop for WorkDirectory {
    fn drop(&mut self) {
        if let Self::Requested { path, lock } = self {
            let _ = std::fs::remove_file(path.join(SIMULATOR_ARMS_FILE));
            // INVARIANT: Release immediately even if a child has forked and has yet to exec.
            let _ = lock.unlock();
        }
    }
}

fn write_arm_config(
    arm: &str,
    directory: &Path,
    input: ControllerConfigInput,
    uses_local_hardware: bool,
) -> anyhow::Result<ConfiguredArm> {
    let name = arm.parse()?;
    let config = ControllerConfig::try_from(input)
        .with_context(|| format!("Invalid config for arm {arm}"))?;
    if uses_local_hardware
        || config
            .backend
            .as_ref()
            .is_some_and(|backend| backend.name == hebbian_rua_so101::FEETECH_BACKEND_NAME)
    {
        crate::controller_backend::validate_backend(&config)
            .with_context(|| format!("Invalid config for arm {arm}"))?;
    }
    let config_path = directory.join(format!("{arm}.json"));
    let mut staged = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(&mut staged, &config)?;
    staged
        .persist(&config_path)
        .with_context(|| format!("Cannot write {}", config_path.display()))?;
    Ok(ConfiguredArm {
        name,
        config,
        config_path,
    })
}

fn clear_simulator_arms(directory: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(directory.join(SIMULATOR_ARMS_FILE)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("Cannot clear the previous simulator arm list"),
    }
}

fn publish_simulator_arms<'a>(
    directory: &Path,
    arms: impl IntoIterator<Item = &'a ConfiguredArm>,
) -> anyhow::Result<()> {
    let names: Vec<&str> = arms.into_iter().map(|arm| arm.name.as_str()).collect();
    let mut manifest = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(&mut manifest, &names)?;
    manifest.persist(directory.join(SIMULATOR_ARMS_FILE))?;
    tracing::info!(
        socket_directory = %directory.display(),
        arms = ?names,
        "Simulator plant sockets are ready"
    );
    Ok(())
}

fn apply_camera_overrides(
    cameras: &mut BTreeMap<String, String>,
    usb_cameras: &mut BTreeMap<String, String>,
    overrides: Vec<(String, Option<String>)>,
) {
    usb_cameras.retain(|name, _| !cameras.contains_key(name));
    for (name, device) in overrides {
        usb_cameras.remove(&name);
        match device {
            Some(device) => cameras.insert(name, device),
            None => cameras.remove(&name),
        };
    }
}

pub(crate) fn serve(
    arguments: ServeArguments,
    web: WebSettings,
    workspace_catalog: Option<crate::workspace_catalog::WorkspaceCatalogFactory>,
) -> anyhow::Result<()> {
    configuration::serve(arguments, web, workspace_catalog)
}
