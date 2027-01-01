use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use hebbian_contracts::{ControllerPairingFailure, So101Enrollment};
use hebbian_rua_controller::controller_transport::ControllerInstanceId;
use hebbian_rua_controller_cloud::redeem_controller_pairing_code;
use serde::{Deserialize, Serialize};
use tonic::transport::{ClientTlsConfig, Endpoint};
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PlantSelection {
    ConfiguredHardware,
    Simulator { socket_directory: PathBuf },
    NoPhysicsStandIn,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SharedAssignment {
    pub plant: PlantSelection,
    pub control_groups: Vec<(String, PathBuf)>,
}

impl SharedAssignment {
    // INVARIANT: Publish the credential and its assignment together, only for
    // the lifetime of this listener. Never expose the credential in argv or logs.
    pub fn publish(
        mut self,
        path: &Path,
        address: std::net::SocketAddr,
        credential: Uuid,
    ) -> anyhow::Result<(tempfile::TempPath, std::fs::File)> {
        ensure!(
            address.ip().is_loopback(),
            "Shared configuration requires loopback"
        );
        for (_, configuration_path) in &mut self.control_groups {
            *configuration_path = std::path::absolute(&*configuration_path)?;
        }
        let mut staged = tempfile::NamedTempFile::new_in(connection_directory(path))?;
        serde_json::to_writer(
            &mut staged,
            &RememberedController {
                endpoint: format!("http://{address}"),
                credential,
                shared: Some(self),
                binding: None,
            },
        )?;
        // WHY: A crash can leave a connection file behind after the port is reused.
        // Require the publishing listener to still own this exact file.
        staged.as_file().try_lock()?;
        let listener_lock = staged.persist(path)?;
        let published_path = tempfile::TempPath::try_from_path(path)?;
        let quote = |value: &Path| value.display().to_string().replace('\'', "'\\''");
        let launch = if crate::entrypoint::started_by_cli() {
            "rua controller start".to_owned()
        } else {
            format!("'{}' controller", quote(&std::env::current_exe()?))
        };
        eprintln!(
            "Start controller: {launch} --connection-file '{}'",
            quote(&path.canonicalize()?)
        );
        Ok((published_path, listener_lock))
    }
}

// ROBOT-SAFETY: An enrollment always pins the permitted plant, including when
// the operator selected a stand-in. Only operator-managed connections omit it.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum EnrollmentBinding {
    StandIn,
    So101 { arm: So101Enrollment },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RememberedController {
    endpoint: String,
    credential: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shared: Option<SharedAssignment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binding: Option<EnrollmentBinding>,
}

#[derive(Clone)]
pub(crate) struct ControllerTarget {
    pub endpoint: Endpoint,
    pub credential: String,
    pub shared: Option<SharedConnection>,
    pub binding: Option<EnrollmentBinding>,
    pub instance: ControllerInstanceId,
}

pub(crate) fn claim_saved_connection(
    path: &Path,
    pair: bool,
    address: Option<String>,
) -> anyhow::Result<std::fs::File> {
    let connection_lock = lock_connection(path)?;
    if pair {
        pair_controller(
            address.context("Pairing needs a controller endpoint")?,
            path,
            PairingDestination::Replace,
        )?;
    }
    Ok(connection_lock)
}

pub(crate) fn pair_new_controller(
    address: String,
    path: &Path,
    so101: Option<&str>,
) -> anyhow::Result<()> {
    let result = lock_connection(path).and_then(|_connection_lock| {
        let binding = match so101 {
            Some(serial) => EnrollmentBinding::So101 {
                arm: crate::so101::connected_enrollment(serial)
                    .map_err(|_| anyhow::anyhow!(ControllerPairingFailure::HardwareUnavailable))?,
            },
            None => EnrollmentBinding::StandIn,
        };
        pair_controller(address, path, PairingDestination::CreateNew(binding))
    });
    result.map_err(|error| {
        let reason = if let Some(reason) = error.downcast_ref::<ControllerPairingFailure>() {
            *reason
        } else if matches!(
            error.downcast_ref::<std::fs::TryLockError>(),
            Some(std::fs::TryLockError::WouldBlock)
        ) {
            ControllerPairingFailure::ConnectionInUse
        } else if error.is::<io::Error>() {
            ControllerPairingFailure::StorageUnavailable
        } else {
            ControllerPairingFailure::ServiceUnavailable
        };
        // INVARIANT: Only a closed set of diagnostics may cross the companion boundary.
        let _ = serde_json::to_writer(io::stdout(), &reason);
        anyhow::anyhow!("{reason}")
    })
}

#[derive(Clone)]
pub(crate) struct SharedConnection {
    pub assignment: SharedAssignment,
    publication: std::sync::Arc<std::fs::File>,
}

impl SharedConnection {
    fn is_active(&self) -> bool {
        matches!(
            self.publication.try_lock_shared(),
            Err(std::fs::TryLockError::WouldBlock)
        )
    }
}

impl ControllerTarget {
    pub fn assignment_is_active(&self) -> bool {
        self.shared.as_ref().is_none_or(SharedConnection::is_active)
    }

    pub(crate) fn load(
        address: Option<String>,
        connection_file: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        let (endpoint, credential, shared, binding) = if let Some(address) = address {
            ensure!(
                connection_file.is_none(),
                "Use --connection-file without --server-endpoint to load a saved connection"
            );
            let credential = std::env::var("RUA_CONTROLLER_CREDENTIAL")
                .context("Missing controller credential")?;
            let endpoint = Endpoint::from_shared(address)?;
            let endpoint = match endpoint.uri().scheme_str() {
                Some("https") => endpoint.tls_config(ClientTlsConfig::new().with_native_roots())?,
                Some("http")
                    if endpoint
                        .uri()
                        .host()
                        .and_then(|host| host.parse::<std::net::IpAddr>().ok())
                        .is_some_and(|address| address.is_loopback()) =>
                {
                    endpoint
                }
                _ => anyhow::bail!("Controller endpoint must use HTTPS or a loopback IP"),
            };
            (endpoint, credential, None, None)
        } else {
            let path = connection_file.map_or_else(default_connection_file, Ok)?;
            let (remembered, publication) = read_connection(&path)?;
            let endpoint = if remembered.shared.is_some() {
                ensure!(
                    remembered.binding.is_none(),
                    "An enrolled robot requires a network assignment"
                );
                let endpoint = Endpoint::from_shared(remembered.endpoint)?;
                ensure!(
                    endpoint.uri().scheme_str() == Some("http")
                        && endpoint.uri().host() == Some("127.0.0.1"),
                    "Shared configuration requires a loopback listener"
                );
                endpoint
            } else {
                https_endpoint(&remembered.endpoint)?
            };
            (
                endpoint,
                remembered.credential.to_string(),
                remembered.shared.map(|assignment| SharedConnection {
                    assignment,
                    publication: std::sync::Arc::new(publication),
                }),
                remembered.binding,
            )
        };
        ensure!(
            shared.as_ref().is_none_or(SharedConnection::is_active),
            "The local server is no longer publishing this connection. Start the server first."
        );
        ensure!(!credential.is_empty(), "Empty controller credential");
        Ok(Self {
            endpoint,
            credential,
            shared,
            binding,
            instance: ControllerInstanceId(*Uuid::new_v4().as_bytes()),
        })
    }
}

fn https_endpoint(address: &str) -> anyhow::Result<Endpoint> {
    let endpoint = Endpoint::from_shared(address.to_owned())?;
    ensure!(
        endpoint.uri().scheme_str() == Some("https"),
        "Controller pairing requires HTTPS"
    );
    Ok(endpoint.tls_config(ClientTlsConfig::new().with_native_roots())?)
}

pub(crate) fn default_connection_file() -> anyhow::Result<PathBuf> {
    let directory = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .context("Specify a controller connection file with --connection-file")?;
    Ok(directory.join("rua/controller.json"))
}

fn connection_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn lock_connection(path: &Path) -> anyhow::Result<std::fs::File> {
    let directory = connection_directory(path);
    std::fs::create_dir_all(directory)?;
    let lock_path = path.with_added_extension("lock");
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .mode(0o600)
        .open(&lock_path)
        .with_context(|| format!("Cannot open {}", lock_path.display()))?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.uid() == nix::unistd::geteuid().as_raw(),
        "Invalid saved controller connection lock"
    );
    file.try_lock().with_context(|| {
        format!(
            "Cannot claim saved controller connection {}",
            path.display()
        )
    })?;
    Ok(file)
}

fn read_connection(path: &Path) -> anyhow::Result<(RememberedController, std::fs::File)> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| {
            format!(
                "Cannot open saved controller connection {}; use --pair to enroll",
                path.display()
            )
        })?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.uid() == nix::unistd::geteuid().as_raw()
            && metadata.permissions().mode().trailing_zeros() >= 6,
        "Saved controller connection must be private"
    );
    let remembered: RememberedController = serde_json::from_reader(&file)
        .map_err(|_| anyhow::anyhow!("Invalid saved controller connection"))?;
    Ok((remembered, file))
}

enum PairingDestination {
    Replace,
    CreateNew(EnrollmentBinding),
}

fn pair_controller(
    address: String,
    path: &Path,
    destination: PairingDestination,
) -> anyhow::Result<()> {
    let endpoint = https_endpoint(&address).context(ControllerPairingFailure::SecureConnection)?;
    if matches!(destination, PairingDestination::CreateNew(_)) {
        match path.symlink_metadata() {
            Ok(_) => {
                return Err(
                    anyhow::anyhow!("Connection already exists at {}", path.display())
                        .context(ControllerPairingFailure::ConnectionExists),
                );
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    let temporary = tempfile::NamedTempFile::new_in(connection_directory(path))?;
    temporary
        .as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    if matches!(destination, PairingDestination::Replace) {
        eprint!("Controller pairing code: ");
        io::stderr().flush()?;
    }
    let mut code = String::new();
    io::stdin().read_line(&mut code)?;
    let code = Uuid::parse_str(code.trim()).context(ControllerPairingFailure::CodeRejected)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let credential = runtime
        .block_on(redeem_controller_pairing_code(endpoint, code))
        .map_err(|error| {
            let reason = if error.is::<tonic::transport::Error>() {
                ControllerPairingFailure::SecureConnection
            } else if error
                .downcast_ref::<tonic::Status>()
                .is_some_and(|status| status.code() == tonic::Code::Unauthenticated)
            {
                ControllerPairingFailure::CodeRejected
            } else {
                ControllerPairingFailure::ServiceUnavailable
            };
            error.context(reason)
        })?;
    save_connection(temporary, path, destination, address, credential)
        .context(ControllerPairingFailure::SaveAfterRedemption)
}

fn save_connection(
    mut temporary: tempfile::NamedTempFile,
    path: &Path,
    destination: PairingDestination,
    address: String,
    credential: Uuid,
) -> anyhow::Result<()> {
    let binding = match destination {
        PairingDestination::Replace => None,
        PairingDestination::CreateNew(binding) => Some(binding),
    };
    let create_new = binding.is_some();
    serde_json::to_writer(
        temporary.as_file_mut(),
        &RememberedController {
            endpoint: address,
            shared: None,
            binding,
            credential,
        },
    )?;
    temporary.as_file().sync_all()?;
    if create_new {
        temporary.persist_noclobber(path)
    } else {
        temporary.persist(path)
    }
    .with_context(|| format!("Cannot save controller connection {}", path.display()))?;
    eprintln!("Controller connection saved");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enrollment_pins_the_arm_across_restarts_and_cannot_overwrite_it() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("controller.json");
        let arm = So101Enrollment {
            serial: "ARM_A".to_owned().try_into().map_err(anyhow::Error::msg)?,
            setup_toml: "profile = 'so101'".into(),
            calibration_json: "{}".into(),
        };
        let save = |destination| {
            save_connection(
                tempfile::NamedTempFile::new_in(directory.path())?,
                &path,
                destination,
                "https://localhost".into(),
                Uuid::new_v4(),
            )
        };
        save(PairingDestination::CreateNew(EnrollmentBinding::So101 {
            arm: arm.clone(),
        }))?;
        assert!(save(PairingDestination::CreateNew(EnrollmentBinding::StandIn)).is_err());
        let (connection, _) = read_connection(&path)?;
        assert!(
            matches!(connection.binding, Some(EnrollmentBinding::So101 { arm: saved }) if saved == arm)
        );
        save(PairingDestination::Replace)?;
        assert!(read_connection(&path)?.0.binding.is_none());
        Ok(())
    }
}
