mod configuration;
pub(crate) use configuration::controller_credential;

pub(crate) use configuration::{ConfigurationDenial, check_setup};

use std::collections::BTreeMap;
use std::fs::{DirBuilder, File, OpenOptions, Permissions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::Context;
use hebbian_rua_controller::config::{ControllerConfig, ControllerConfigInput};
use hebbian_rua_server::web::WebSettings;

use crate::commands::ServeArguments;
use crate::controller_setup::ConfiguredControlGroup;

const SIMULATOR_CONTROL_GROUPS_FILE: &str = ".simulator-control-groups.json";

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
            let _ = std::fs::remove_file(path.join(SIMULATOR_CONTROL_GROUPS_FILE));
            // INVARIANT: Release immediately even if a child has forked and has yet to exec.
            let _ = lock.unlock();
        }
    }
}

fn write_control_group_config(
    control_group: &str,
    directory: &Path,
    input: ControllerConfigInput,
    uses_local_hardware: bool,
) -> anyhow::Result<ConfiguredControlGroup> {
    let name = control_group.parse()?;
    let config = ControllerConfig::try_from(input)
        .with_context(|| format!("Invalid config for control group {control_group}"))?;
    if uses_local_hardware
        || config
            .backend
            .as_ref()
            .is_some_and(|backend| backend.name == hebbian_rua_so101::FEETECH_BACKEND_NAME)
    {
        crate::controller_backend::validate_backend(&config)
            .with_context(|| format!("Invalid config for control group {control_group}"))?;
    }
    let config_path = directory.join(format!("{control_group}.json"));
    let mut staged = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(&mut staged, &config)?;
    staged
        .persist(&config_path)
        .with_context(|| format!("Cannot write {}", config_path.display()))?;
    Ok(ConfiguredControlGroup {
        name,
        config,
        config_path,
        adapter_serial: None,
    })
}

fn clear_simulator_control_groups(directory: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(directory.join(SIMULATOR_CONTROL_GROUPS_FILE)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("Cannot clear the previous simulator control group list"),
    }
}

fn publish_simulator_control_group_names(directory: &Path, names: &[&str]) -> anyhow::Result<()> {
    let mut manifest = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(&mut manifest, &names)?;
    manifest.persist(directory.join(SIMULATOR_CONTROL_GROUPS_FILE))?;
    tracing::info!(
        socket_directory = %directory.display(),
        control_groups = ?names,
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
    web: &WebSettings,
    extensions: crate::ServerExtensions,
) -> anyhow::Result<()> {
    configuration::serve(arguments, web, extensions)
}
