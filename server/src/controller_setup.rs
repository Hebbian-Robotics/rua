use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use anyhow::{Context, ensure};
use hebbian_rua_controller::config::{ControllerConfig, ControllerConfigInput};
use hebbian_rua_controller::hardware::profile::DeviceSource;
use hebbian_rua_controller_cloud::{
    CONFIGURATION_LIMIT, fetch_controller_manifest, fetch_controller_model,
    wire::{AssignedControlGroup, ControllerConfiguration, ControllerModel},
};
pub(crate) use hebbian_rua_so101::selection::MissingUsbAdapter;
use prost::Message;
use std::fmt::Write as _;
use std::io::{Read, Write};

use crate::controller_connection::EnrollmentBinding;

pub(crate) const DEFAULT_STAND_IN_LAG_SECONDS: f64 = 0.05;

pub(crate) fn read_config(path: &Path) -> anyhow::Result<ControllerConfigInput> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("Cannot read the config {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("Invalid config {}", path.display()))
}

fn bound_config(
    path: &Path,
) -> anyhow::Result<(ControllerConfig, Option<hebbian_contracts::AdapterSerial>)> {
    let mut input = read_config(path)?;
    let serial = crate::Backend::bind_device(&mut input, DeviceSource::Configured)?;
    let config = ControllerConfig::try_from(input)
        .with_context(|| format!("Invalid config {}", path.display()))?;
    Ok((config, serial))
}

pub(crate) fn load_config(path: &Path) -> anyhow::Result<ControllerConfig> {
    Ok(bound_config(path)?.0)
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
    let groups = control_groups
        .iter()
        .map(|(name, path)| {
            let (config, adapter_serial) =
                bound_config(path).with_context(|| format!("Control group {name}"))?;
            Ok(ConfiguredControlGroup {
                name: name.parse()?,
                config,
                config_path: path.clone(),
                adapter_serial,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    validate_adapter_assignments(&groups)?;
    Ok(groups)
}

pub(crate) fn validate_adapter_assignments(
    control_groups: &[ConfiguredControlGroup],
) -> anyhow::Result<()> {
    // INVARIANT: One adapter drives one control group, including adapters a
    // provisioned control group holds without naming them in the configuration.
    let mut adapters = std::collections::BTreeSet::new();
    for control_group in control_groups {
        if let Some(serial) = &control_group.adapter_serial {
            ensure!(
                adapters.insert(serial.as_str().to_ascii_lowercase()),
                "Adapter {serial} is assigned to more than one control group"
            );
        }
    }
    Ok(())
}

pub(crate) struct DownloadedControlGroups {
    pub control_groups: Vec<(String, PathBuf)>,
    pub id: uuid::Uuid,
    _directory: tempfile::TempDir,
}

pub(crate) fn download_control_groups(
    endpoint: &tonic::transport::Endpoint,
    credential: &str,
    binding: Option<&EnrollmentBinding>,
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
    install_configuration(configuration, directory, binding, wait_for_usb, |digest| {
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
        None,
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
    binding: Option<&EnrollmentBinding>,
    wait_for_usb: Option<&AtomicBool>,
    mut load_model: impl FnMut([u8; 32]) -> anyhow::Result<ControllerModel>,
) -> anyhow::Result<DownloadedControlGroups> {
    let id = validate_assignment(&configuration)?;
    if let Some(binding) = binding {
        validate_enrolled_groups(binding, &configuration.control_groups)?;
    }
    let control_groups = configuration
        .control_groups
        .into_iter()
        .map(|control_group| {
            let model = load_model(control_group.expected_model_digest()?)?;
            let path = install_control_group(
                &control_group,
                model,
                directory.path(),
                binding,
                wait_for_usb,
            )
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

fn validate_enrolled_groups(
    binding: &EnrollmentBinding,
    control_groups: &[AssignedControlGroup],
) -> anyhow::Result<()> {
    let [group] = control_groups else {
        anyhow::bail!("An enrolled robot requires exactly one assigned control group");
    };
    let expected_serial = match binding {
        EnrollmentBinding::StandIn => None,
        EnrollmentBinding::So101 { arm } => Some(arm.serial.as_str()),
    };
    ensure!(
        group.usb_serial.as_deref() == expected_serial,
        "The assigned USB adapter does not match the enrolled robot"
    );
    Ok(())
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
    binding: Option<&EnrollmentBinding>,
    wait_for_usb: Option<&AtomicBool>,
) -> anyhow::Result<PathBuf> {
    let directory = directory.join(&control_group.name);
    let mut input = hebbian_rua_controller_cloud::assets::install_assets(
        &control_group.config_json,
        model,
        &directory,
    )
    .map_err(|error| {
        // WHY: A parser diagnostic can contain raw calibration values from the assignment.
        if matches!(binding, Some(EnrollmentBinding::So101 { .. })) {
            anyhow::anyhow!("Cannot load the assigned SO-101 configuration and model")
        } else {
            error
        }
    })?;
    input.trace_directory = hebbian_rua_controller::config::default_trace_directory();
    // ROBOT-SAFETY: Check the assigned model, limits and enrolled calibration
    // before the driver resolves any device supplied by the server.
    match binding {
        Some(EnrollmentBinding::StandIn) => ensure!(
            input.backend.is_none() && input.sim_plant.is_none(),
            "A stand-in enrollment cannot be assigned a hardware or simulator backend"
        ),
        Some(EnrollmentBinding::So101 { arm }) => {
            crate::so101::verify_configuration(arm, &input).map_err(|_| {
                anyhow::anyhow!("The assigned SO-101 does not match the enrolled hardware, profile or calibration")
            })?;
        }
        None => {}
    }
    let serial = control_group
        .usb_serial
        .clone()
        .map(hebbian_contracts::AdapterSerial::try_from)
        .transpose()
        .map_err(anyhow::Error::msg)?;
    crate::Backend::bind_device(
        &mut input,
        DeviceSource::Assigned {
            serial: serial
                .as_ref()
                .map(hebbian_contracts::AdapterSerial::as_str),
            shutdown: wait_for_usb,
        },
    )?;
    if let Some(EnrollmentBinding::So101 { arm }) = binding {
        // ROBOT-SAFETY: Binding only resolves a port. Check local calibration
        // after the wait and before publishing a runnable configuration.
        crate::so101::verify_local_setup(arm).map_err(|_| {
            anyhow::anyhow!("Local SO-101 setup or calibration differs from the enrollment")
        })?;
    }
    let config_path = directory.join("arm.json");
    std::fs::write(&config_path, serde_json::to_vec(&input)?)?;
    Ok(config_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hebbian_rua_controller_cloud::assets::mesh_paths;
    use hebbian_rua_controller_cloud::wire::ModelAsset;
    use hebbian_rua_server::profile::{
        JointLimitSource, controller_config_input, load_robot_profile,
    };

    fn bundle() -> anyhow::Result<(AssignedControlGroup, ControllerModel)> {
        let profiles = Path::new(env!("CARGO_MANIFEST_DIR")).join("../robots");
        let profile = load_robot_profile(&profiles, "so101-sim-only-no-real-arm")?;
        let mut config = controller_config_input(&profile, "arm", JointLimitSource::Urdf, None)?;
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
    fn enrollment_rejects_missing_substituted_and_extra_adapters() -> anyhow::Result<()> {
        let binding = EnrollmentBinding::So101 {
            arm: hebbian_contracts::So101Enrollment {
                serial: "ARM_A".to_owned().try_into().map_err(anyhow::Error::msg)?,
                setup_toml: String::new(),
                calibration_json: String::new(),
            },
        };
        let mut groups = [AssignedControlGroup::default()];
        assert!(validate_enrolled_groups(&binding, &groups).is_err());
        groups[0].usb_serial = Some("ARM_B".into());
        assert!(validate_enrolled_groups(&binding, &groups).is_err());
        groups[0].usb_serial = Some("ARM_A".into());
        validate_enrolled_groups(&binding, &groups)?;
        assert!(validate_enrolled_groups(&EnrollmentBinding::StandIn, &groups).is_err());
        let extra = [groups[0].clone(), groups[0].clone()];
        assert!(validate_enrolled_groups(&binding, &extra).is_err());
        Ok(())
    }

    #[test]
    fn a_stand_in_cannot_be_reassigned_to_hardware_without_a_serial() -> anyhow::Result<()> {
        let (mut group, model) = bundle()?;
        let install = |group: AssignedControlGroup| {
            install_configuration(
                ControllerConfiguration {
                    control_groups: vec![group],
                    configuration_id: uuid::Uuid::new_v4().as_bytes().to_vec(),
                },
                tempfile::tempdir()?,
                Some(&EnrollmentBinding::StandIn),
                None,
                |_| Ok(model.clone()),
            )
        };
        install(group.clone())?;
        let mut config: serde_json::Value = serde_json::from_slice(&group.config_json)?;
        config["backend"] = serde_json::json!({"name": "feetech", "settings": {}});
        group.config_json = serde_json::to_vec(&config)?;
        let error = install(group).err().context("Stand-in accepted hardware")?;
        assert!(format!("{error:#}").contains("A stand-in enrollment"));
        Ok(())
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
        let installed = install_control_group(&assigned, model, destination.path(), None, None)?;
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
            let result =
                install_control_group(&control_group, model, destination.path(), None, None);
            assert_eq!(
                result.err().as_ref().map(ToString::to_string).as_deref(),
                Some(error_message)
            );
            assert!(!destination.path().join("arm/arm.json").exists());
        }
        Ok(())
    }
}
