use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use hebbian_rua_controller::config::{ControllerConfig, ControllerConfigInput};
use hebbian_rua_controller_cloud::{
    CONFIGURATION_LIMIT, fetch_controller_manifest, fetch_controller_model,
    wire::{AssignedControlGroup, ControllerConfiguration, ControllerModel},
};
use hebbian_rua_so101::discovery::{ControllerMatch, ControllerSerial, discover};
use hebbian_rua_so101::setup::default_arm_config_directory;
use prost::Message;
use std::fmt::Write as _;
use std::io::{Read, Write};

pub(crate) const DEFAULT_STAND_IN_LAG_SECONDS: f64 = 0.05;

const USB_REFERENCE: &str = "usb-serial:";

pub(crate) fn assigned_usb_reference(serial: &str) -> anyhow::Result<String> {
    let serial = ControllerSerial::parse(serial)?;
    Ok(format!("{USB_REFERENCE}{}", serial.as_str()))
}

pub(crate) fn load_config(path: &Path) -> anyhow::Result<ControllerConfig> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("Cannot read the config {}", path.display()))?;
    let mut config: ControllerConfigInput = serde_json::from_str(&text)
        .with_context(|| format!("Invalid config {}", path.display()))?;
    if config
        .backend
        .as_ref()
        .is_some_and(|backend| backend.name == hebbian_rua_so101::FEETECH_BACKEND_NAME)
    {
        hebbian_rua_so101::config::resolve_port(&mut config, |port| {
            match port.strip_prefix(USB_REFERENCE) {
                Some(expected) => assigned_port(Some(expected), None),
                None => Ok(port.to_owned()),
            }
        })?;
    }
    ControllerConfig::try_from(config).with_context(|| format!("Invalid config {}", path.display()))
}

#[derive(Clone)]
pub(crate) struct ConfiguredControlGroup {
    pub name: hebbian_rua_server::profile::ControlGroupName,
    pub config: ControllerConfig,
    pub config_path: PathBuf,
    // INVARIANT: The control group's identity: the serial of its USB controller board,
    // when the control group is selected by serial.
    pub adapter_serial: Option<hebbian_contracts::AdapterSerial>,
}

pub(crate) fn load_control_groups(
    control_groups: &[(String, PathBuf)],
) -> anyhow::Result<Vec<ConfiguredControlGroup>> {
    control_groups
        .iter()
        .map(|(name, path)| {
            Ok(ConfiguredControlGroup {
                name: name.parse()?,
                config: load_config(path).with_context(|| format!("Control group {name}"))?,
                config_path: path.clone(),
                adapter_serial: None,
            })
        })
        .collect()
}

pub(crate) struct DownloadedControlGroups {
    pub control_groups: Vec<(String, PathBuf)>,
    pub id: uuid::Uuid,
    _directory: tempfile::TempDir,
}

pub(crate) fn download_control_groups(
    endpoint: &tonic::transport::Endpoint,
    credential: &str,
    wait_for_usb: Option<&AtomicBool>,
) -> anyhow::Result<DownloadedControlGroups> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let channel = runtime
        .block_on(async { hebbian_rua_controller_cloud::controller_channel(endpoint.clone()) });
    let configuration = runtime
        .block_on(fetch_controller_manifest(
            channel.clone(),
            credential,
            CONFIGURATION_LIMIT,
        ))
        .context("Cannot fetch the assigned controller configuration")?;
    let directory = tempfile::tempdir()?;
    let cache_directory = std::env::var_os("XDG_CACHE_HOME")
        .filter(|directory| !directory.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .map_or_else(
            || directory.path().join("models"),
            |cache| cache.join("rua/controller-models"),
        );
    install_configuration(configuration, directory, wait_for_usb, |digest| {
        runtime.block_on(cached_controller_model(
            &channel,
            credential,
            &cache_directory,
            digest,
        ))
    })
}

pub(crate) fn validate_assignment(
    configuration: &ControllerConfiguration,
) -> anyhow::Result<uuid::Uuid> {
    hebbian_rua_server::profile::validate_control_group_names(
        configuration
            .control_groups
            .iter()
            .map(|control_group| control_group.name.as_str()),
    )?;
    ensure!(
        !configuration.control_groups.is_empty(),
        "The assigned configuration has no control groups"
    );
    uuid::Uuid::from_slice(&configuration.configuration_id)
        .context("Invalid controller configuration ID")
}

pub(crate) fn install_cached_assignment(
    configuration: ControllerConfiguration,
    cache: &Path,
    shutdown: &AtomicBool,
) -> anyhow::Result<DownloadedControlGroups> {
    install_configuration(
        configuration,
        tempfile::tempdir()?,
        Some(shutdown),
        |digest| {
            let file = cache.join(format!("{}.pb", model_name(&digest)?));
            read_cached_model(&file, &digest)?.context("Missing or corrupt controller model")
        },
    )
}

fn install_configuration(
    configuration: ControllerConfiguration,
    directory: tempfile::TempDir,
    wait_for_usb: Option<&AtomicBool>,
    mut load_model: impl FnMut([u8; 32]) -> anyhow::Result<ControllerModel>,
) -> anyhow::Result<DownloadedControlGroups> {
    let id = validate_assignment(&configuration)?;
    let control_groups = configuration
        .control_groups
        .into_iter()
        .map(|control_group| {
            let model = load_model(control_group.expected_model_digest()?)?;
            let path = install_control_group(&control_group, model, directory.path(), wait_for_usb)
                .with_context(|| {
                    format!(
                        "Cannot set up assigned control group {}",
                        control_group.name
                    )
                })?;
            Ok((control_group.name, path))
        })
        .collect::<anyhow::Result<_>>()?;
    Ok(DownloadedControlGroups {
        control_groups,
        id,
        _directory: directory,
    })
}

fn model_name(digest: &[u8; 32]) -> Result<String, std::fmt::Error> {
    let mut name = String::with_capacity(digest.len() * 2);
    for byte in digest {
        write!(name, "{byte:02x}")?;
    }
    Ok(name)
}

pub(crate) async fn cached_controller_model(
    channel: &tonic::transport::Channel,
    credential: &str,
    cache: &Path,
    digest: [u8; 32],
) -> anyhow::Result<ControllerModel> {
    std::fs::create_dir_all(cache).context("Cannot create the controller model cache")?;
    let name = model_name(&digest)?;
    let model_file = cache.join(format!("{name}.pb"));
    let lock_path = cache.join(format!("{name}.lock"));
    // WHY: The lock covers the cold download so different controller processes do not
    // fetch the same model at once. The OS releases it if a process exits.
    let _lock = tokio::task::spawn_blocking(move || -> std::io::Result<_> {
        let lock = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;
        lock.lock()?;
        Ok(lock)
    })
    .await?
    .context("Cannot lock the controller model cache")?;
    if let Some(model) = read_cached_model(&model_file, &digest)? {
        return Ok(model);
    }

    let model = fetch_controller_model(channel.clone(), credential, &digest, CONFIGURATION_LIMIT)
        .await
        .context("Cannot download the assigned controller model")?;
    let mut temporary = tempfile::NamedTempFile::new_in(cache)?;
    temporary.write_all(&model.encode_to_vec())?;
    temporary.persist(model_file)?;
    Ok(model)
}

fn read_cached_model(path: &Path, digest: &[u8; 32]) -> anyhow::Result<Option<ControllerModel>> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    file.take(CONFIGURATION_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > CONFIGURATION_LIMIT {
        return Ok(None);
    }
    Ok(ControllerModel::decode(bytes.as_slice())
        .ok()
        .filter(|model| &model.digest() == digest))
}

fn install_control_group(
    control_group: &AssignedControlGroup,
    model: ControllerModel,
    directory: &Path,
    wait_for_usb: Option<&AtomicBool>,
) -> anyhow::Result<PathBuf> {
    let directory = directory.join(&control_group.name);
    let mut input = hebbian_rua_controller_cloud::assets::install_assets(
        &control_group.config_json,
        model,
        &directory,
    )?;
    input.trace_directory = hebbian_rua_controller::config::default_trace_directory();
    resolve_usb(
        &mut input,
        control_group.usb_serial.as_deref(),
        wait_for_usb,
    )?;
    let config_path = directory.join("arm.json");
    std::fs::write(&config_path, serde_json::to_vec(&input)?)?;
    Ok(config_path)
}

fn resolve_usb(
    input: &mut ControllerConfigInput,
    expected: Option<&str>,
    wait_for_usb: Option<&AtomicBool>,
) -> anyhow::Result<()> {
    if let Some(backend) = &input.backend {
        ensure!(
            backend.name == hebbian_rua_so101::FEETECH_BACKEND_NAME,
            "Automatic setup supports Feetech hardware; supply --control-group for this backend"
        );
        hebbian_rua_so101::config::resolve_port(input, |_| assigned_port(expected, wait_for_usb))?;
    }
    Ok(())
}

fn assigned_port(
    expected: Option<&str>,
    wait_for_usb: Option<&AtomicBool>,
) -> anyhow::Result<String> {
    let expected = expected.context("The server must assign a USB adapter serial for this arm")?;
    let expected = ControllerSerial::parse(expected)?;
    let directory = default_arm_config_directory()?;
    // WHY: Poll locally before refetching the assignment so missing adapters
    // don't make idle controllers continually download model and policy files.
    let deadline = Instant::now() + Duration::from_mins(1);
    let mut reported_wait = false;
    loop {
        let candidates = discover(&directory)?;
        let selection = select_usb_port(&expected, &candidates).map(str::to_owned);
        if let Err(error) = &selection
            && error.is::<MissingUsbAdapter>()
            && wait_for_usb.is_some_and(|shutdown| !shutdown.load(Ordering::Acquire))
            && Instant::now() < deadline
        {
            if !reported_wait {
                eprintln!("Waiting for USB adapter {}", expected.as_str());
                reported_wait = true;
            }
            std::thread::sleep(Duration::from_secs(1));
        } else {
            return selection;
        }
    }
}

#[derive(Debug)]
pub(crate) struct MissingUsbAdapter(String);

impl std::fmt::Display for MissingUsbAdapter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "USB adapter {} is not connected", self.0)
    }
}

impl std::error::Error for MissingUsbAdapter {}

fn select_usb_port<'a>(
    expected: &ControllerSerial,
    candidates: &'a [ControllerMatch],
) -> anyhow::Result<&'a str> {
    if candidates.iter().any(|candidate| {
        matches!(candidate, ControllerMatch::AmbiguousSerial { serial, .. } if serial == expected)
    }) {
        bail!("USB adapter serial {} identifies multiple ports", expected.as_str());
    }
    let mut ports = candidates.iter().filter_map(|candidate| match candidate {
        ControllerMatch::Registered { controller, .. }
        | ControllerMatch::Unregistered { controller }
            if &controller.serial == expected =>
        {
            Some(controller.port.as_str())
        }
        ControllerMatch::Registered { .. }
        | ControllerMatch::Unregistered { .. }
        | ControllerMatch::MissingSerial { .. }
        | ControllerMatch::InvalidSerial { .. }
        | ControllerMatch::AmbiguousSerial { .. } => None,
    });
    let port = ports
        .next()
        .ok_or_else(|| MissingUsbAdapter(expected.as_str().to_owned()))?;
    if ports.next().is_some() {
        bail!(
            "USB adapter serial {} identifies multiple ports",
            expected.as_str()
        );
    }
    Ok(port)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hebbian_rua_controller_cloud::assets::mesh_paths;
    use hebbian_rua_controller_cloud::wire::ModelAsset;
    use hebbian_rua_server::profile::{
        JointLimitSource, controller_config_input, load_robot_profile,
    };
    use hebbian_rua_so101::discovery::UsbController;

    fn bundle() -> anyhow::Result<(AssignedControlGroup, ControllerModel)> {
        let profiles = Path::new(env!("CARGO_MANIFEST_DIR")).join("../robots");
        let profile = load_robot_profile(&profiles, "so101-sim-only-no-real-arm")?;
        let mut config =
            controller_config_input(&profile, "arm", JointLimitSource::Urdf, &profiles)?;
        let urdf = Path::new(&config.urdf);
        let model = urdf_rs::read_file(urdf)?;
        let model_directory = urdf.parent().context("URDF has no model directory")?;
        let mut assets = vec![ModelAsset {
            path: "model.urdf".into(),
            content: std::fs::read(urdf)?.into(),
        }];
        for mesh in mesh_paths(&model) {
            assets.push(ModelAsset {
                path: mesh.into(),
                content: std::fs::read(model_directory.join(mesh))?.into(),
            });
        }
        config.urdf = "model.urdf".into();
        let model = ControllerModel { assets };
        Ok((
            AssignedControlGroup {
                name: "arm".into(),
                config_json: serde_json::to_vec(&config)?,
                usb_serial: None,
                model_digest: model.digest().to_vec(),
            },
            model,
        ))
    }

    #[test]
    fn model_cache_rejects_corrupt_content() -> anyhow::Result<()> {
        let cache = tempfile::tempdir()?;
        let model_file = cache.path().join("model.pb");
        let (control_group, model) = bundle()?;
        let digest = control_group.expected_model_digest()?;
        assert!(read_cached_model(&model_file, &digest)?.is_none());
        std::fs::write(&model_file, model.encode_to_vec())?;
        assert_eq!(read_cached_model(&model_file, &digest)?, Some(model));
        std::fs::write(&model_file, ControllerModel::default().encode_to_vec())?;
        assert!(read_cached_model(&model_file, &digest)?.is_none());
        Ok(())
    }

    #[test]
    fn the_downloaded_model_loads_from_its_local_directory() -> anyhow::Result<()> {
        let destination = tempfile::tempdir()?;
        let (control_group, model) = bundle()?;
        let config = load_config(&install_control_group(
            &control_group,
            model,
            destination.path(),
            None,
        )?)?;
        let urdf = destination.path().join("arm/assets/model.urdf");
        assert_eq!(Path::new(&config.urdf), urdf);
        let model = urdf_rs::read_file(&urdf)?;
        let directory = urdf.parent().context("Expected a model directory")?;
        let meshes = mesh_paths(&model);
        assert!(!meshes.is_empty() && meshes.iter().all(|mesh| directory.join(mesh).is_file()));
        Ok(())
    }

    #[test]
    fn policy_path_points_to_the_downloaded_file() -> anyhow::Result<()> {
        let destination = tempfile::tempdir()?;
        let (mut assigned, mut model) = bundle()?;
        let mut config: serde_json::Value = serde_json::from_slice(&assigned.config_json)?;
        config["policy"] = serde_json::json!({
            "kind": "so101_pose_v1",
            "onnx": "policy.onnx",
            "reach_deadline_seconds": 10.0,
            "settle_dwell_seconds": 0.2,
            "settled_velocity_radians_per_second": 0.1,
            "preview_lag_seconds": 0.1,
            "stall_seconds": 2.0,
            "tool_link": "gripper",
            "position_tolerance_meters": 0.01,
            "orientation_tolerance_radians": 0.1
        });
        assigned.config_json = serde_json::to_vec(&config)?;
        let content = b"policy bytes";
        model.assets.push(ModelAsset {
            path: "policy.onnx".into(),
            content: content.as_slice().into(),
        });
        let installed = install_control_group(&assigned, model, destination.path(), None)?;
        let local: ControllerConfigInput = serde_json::from_slice(&std::fs::read(installed)?)?;
        let policy = local
            .policy
            .context("Expected the downloaded policy reference")?;
        assert_eq!(
            Path::new(&policy.onnx),
            destination.path().join("arm/assets/policy.onnx")
        );
        assert_eq!(std::fs::read(policy.onnx)?, content);
        Ok(())
    }

    #[test]
    fn missing_and_duplicate_assets_prevent_setup() -> anyhow::Result<()> {
        let (control_group, valid) = bundle()?;
        let mut missing = valid.clone();
        missing.assets.truncate(1);
        let mut duplicate = valid;
        duplicate.assets.push(duplicate.assets[0].clone());
        for (model, error_message) in [
            (missing, "Assigned control group is missing a URDF mesh"),
            (duplicate, "Duplicate controller asset"),
        ] {
            let destination = tempfile::tempdir()?;
            let result = install_control_group(&control_group, model, destination.path(), None);
            assert_eq!(
                result.err().as_ref().map(ToString::to_string).as_deref(),
                Some(error_message)
            );
            assert!(!destination.path().join("arm/arm.json").exists());
        }
        Ok(())
    }

    #[test]
    fn selects_only_a_unique_port_for_the_assigned_usb_serial() -> anyhow::Result<()> {
        let expected = ControllerSerial::parse("ARM_A")?;
        let candidate = |serial: ControllerSerial, port: &str| ControllerMatch::Unregistered {
            controller: UsbController {
                serial,
                port: port.into(),
            },
        };
        let mut candidates = vec![candidate(ControllerSerial::parse("ARM_B")?, "/dev/other")];
        assert!(select_usb_port(&expected, &candidates).is_err());
        candidates.push(candidate(expected.clone(), "/dev/matched"));
        assert_eq!(select_usb_port(&expected, &candidates)?, "/dev/matched");
        candidates.push(candidate(expected.clone(), "/dev/duplicate"));
        assert!(select_usb_port(&expected, &candidates).is_err());
        let ambiguous = ControllerMatch::AmbiguousSerial {
            serial: expected.clone(),
            ports: vec!["/dev/matched".into(), "/dev/duplicate".into()],
        };
        assert!(select_usb_port(&expected, &[ambiguous]).is_err());
        Ok(())
    }
}
