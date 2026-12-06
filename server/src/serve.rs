mod configuration;

use std::collections::BTreeMap;
use std::fs::{DirBuilder, File, OpenOptions, Permissions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use hebbian_rua_core::config::{ControllerConfig, ControllerConfigInput, SimPlantConfig};
use hebbian_rua_core::profile::{self, Driver, JointLimitSource};
use hebbian_rua_server::controller_process::PlantSelection;
use hebbian_rua_server::web::{MediaCapabilities, WebSettings};
use server_access::new_room_name;

use crate::controller_setup::DEFAULT_STAND_IN_LAG_SECONDS;
use crate::media::{MediaPlan, SIMULATOR_CAMERA_SOCKET};
use crate::run::{ConfiguredArm, ControllerGroup, run_supervised};

use crate::commands::ServeArguments;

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
) -> anyhow::Result<ConfiguredArm> {
    let name = arm.parse()?;
    let config = ControllerConfig::try_from(input)
        .with_context(|| format!("Invalid config for arm {arm}"))?;
    let config_path = directory.join(format!("{arm}.json"));
    std::fs::write(&config_path, serde_json::to_string(&config)?)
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

fn select_arms(profile_arms: &[String], requested: Vec<String>) -> anyhow::Result<Vec<String>> {
    if requested.is_empty() {
        return Ok(profile_arms.to_vec());
    }
    profile::validate_arm_names(requested.iter().map(String::as_str))?;
    for arm in &requested {
        ensure!(
            profile_arms.contains(arm),
            "Unknown arm {arm:?} in this profile"
        );
    }
    Ok(requested)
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

fn load_remote_controller(
    arguments: &ServeArguments,
) -> anyhow::Result<Option<hebbian_rua_server::controller_supervisor::RemoteControllerListener>> {
    use hebbian_rua_server::controller_supervisor::RemoteControllerListener;
    let Some(address) = arguments.controller_listen else {
        return Ok(None);
    };
    let certificate = arguments
        .controller_tls_cert
        .as_ref()
        .context("Missing controller TLS certificate")?;
    let key = arguments
        .controller_tls_key
        .as_ref()
        .context("Missing controller TLS key")?;
    let credential = std::env::var("RUA_CONTROLLER_CREDENTIAL")
        .context("Missing provisioned controller credential")?
        .parse::<uuid::Uuid>()
        .context("The provisioned controller credential must be a UUID")?;
    ensure!(
        credential.get_version() == Some(uuid::Version::Random),
        "The controller credential must be a randomly generated UUID"
    );
    Ok(Some(RemoteControllerListener {
        address,
        credential,
        identity: tonic::transport::Identity::from_pem(
            std::fs::read(certificate)?,
            std::fs::read(key)?,
        ),
    }))
}

fn profile_plant(driver: &Driver, stand_in: bool, directory: &Path) -> PlantSelection {
    if stand_in {
        PlantSelection::NoPhysicsStandIn {
            lag_seconds: DEFAULT_STAND_IN_LAG_SECONDS,
        }
    } else if matches!(driver, Driver::Simulator) {
        PlantSelection::Simulator {
            socket_directory: directory.to_path_buf(),
        }
    } else {
        PlantSelection::ConfiguredHardware
    }
}

pub(crate) fn serve(mut arguments: ServeArguments, mut web: WebSettings) -> anyhow::Result<()> {
    if let Some(path) = arguments.server_config.take() {
        return configuration::serve(&path, arguments, web);
    }
    let remote_controller = load_remote_controller(&arguments)?;
    let capabilities = MediaCapabilities::resolve(&web)?;
    web.media_address = Some(arguments.media_address);
    let profile_directory = arguments
        .profile_directory
        .map_or_else(profile::default_profile_directory, Ok)?;
    let robot_profile = arguments.selection.load_profile(
        &arguments.profile,
        &profile_directory,
        arguments.no_physics_stand_in,
        arguments.policy_onnx.as_deref(),
    )?;
    let arm_names = select_arms(&robot_profile.arms, arguments.arms)?;
    let work_directory = WorkDirectory::open(arguments.work_directory)?;
    let directory = work_directory.path();
    clear_simulator_arms(directory)?;
    let plant = profile_plant(
        &robot_profile.driver,
        arguments.no_physics_stand_in,
        directory,
    );
    let uses_simulator = matches!(plant, PlantSelection::Simulator { .. });
    let uses_hardware = matches!(plant, PlantSelection::ConfiguredHardware);
    let limit_source = if uses_hardware {
        JointLimitSource::Calibration
    } else {
        JointLimitSource::Urdf
    };
    // WHY: The simulator reads each arm's joint stops from the config written below, so a
    // simulated arm and the server's limits both match the mirrored arm.
    let mirrored_arm_limits = if uses_hardware {
        None
    } else {
        arguments.selection.mirrored_arm_joint_limits(
            &robot_profile,
            &profile_directory,
            &directory.join("calibration"),
        )?
    };
    let mut arms: Vec<ConfiguredArm> = Vec::new();
    for arm in arm_names {
        let mut config = profile::controller_config_input(
            &robot_profile,
            &arm,
            limit_source,
            &profile::lerobot_calibration_root(),
        )?;
        if let Some(limits) = &mirrored_arm_limits {
            config.lower_limits = limits.iter().map(|(lower, _)| *lower).collect();
            config.upper_limits = limits.iter().map(|(_, upper)| *upper).collect();
        }
        if uses_simulator {
            config.sim_plant = Some(SimPlantConfig {
                connect_timeout_seconds: arguments.simulator_connect_seconds,
                reply_timeout_seconds: arguments.simulator_reply_seconds,
                real_time: true,
            });
        }
        if let Some(trace_directory) = &arguments.trace_directory {
            config.trace_directory = trace_directory.to_string_lossy().into_owned();
        }
        arms.push(write_arm_config(&arm, directory, config)?);
    }
    if uses_simulator {
        publish_simulator_arms(directory, &arms)?;
    }
    // INVARIANT: The server and the media service must name the same room.
    let room = web.room.get_or_insert_with(new_room_name).clone();
    let mut cameras = robot_profile.cameras;
    let mut usb_cameras = robot_profile.usb_cameras;
    if !uses_hardware {
        usb_cameras.clear();
    }
    apply_camera_overrides(&mut cameras, &mut usb_cameras, arguments.cameras);
    let media = MediaPlan {
        executable: web.media_executable.clone(),
        address: arguments.media_address,
        room,
        cameras,
        usb_cameras,
        simulator_camera_socket: uses_simulator.then(|| directory.join(SIMULATOR_CAMERA_SOCKET)),
    };
    let http_address = &arguments.http_address;
    let controller = remote_controller.map_or(
        crate::run::ControllerDeployment::Local(plant),
        crate::run::ControllerDeployment::Remote,
    );
    run_supervised(
        vec![ControllerGroup {
            name: "main".to_owned(),
            arms,
            deployment: controller,
        }],
        http_address,
        (web, capabilities),
        &media,
    )
}
