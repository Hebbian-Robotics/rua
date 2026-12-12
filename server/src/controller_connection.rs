use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use hebbian_rua_controller::controller_transport::ControllerInstanceId;
use hebbian_rua_server::controller_grpc::redeem_controller_pairing_code;
use serde::{Deserialize, Serialize};
use tonic::transport::{ClientTlsConfig, Endpoint};
use uuid::Uuid;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RememberedController {
    endpoint: String,
    credential: Uuid,
}

#[derive(Clone)]
pub(crate) struct ControllerTarget {
    pub endpoint: Endpoint,
    pub credential: String,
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
        )?;
    }
    Ok(connection_lock)
}

impl ControllerTarget {
    pub(crate) fn load(
        address: Option<String>,
        instance: Option<Uuid>,
        connection_file: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        let (endpoint, credential) = if let Some(address) = address {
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
            (endpoint, credential)
        } else {
            let path = connection_file.map_or_else(default_connection_file, Ok)?;
            let remembered = read_connection(&path)?;
            (
                https_endpoint(&remembered.endpoint)?,
                remembered.credential.to_string(),
            )
        };
        ensure!(!credential.is_empty(), "Empty controller credential");
        Ok(Self {
            endpoint,
            credential,
            instance: ControllerInstanceId(*instance.unwrap_or_else(Uuid::new_v4).as_bytes()),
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
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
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
        .mode(0o600)
        .open(&lock_path)
        .with_context(|| format!("Cannot open {}", lock_path.display()))?;
    file.try_lock().with_context(|| {
        format!(
            "Cannot claim saved controller connection {}",
            path.display()
        )
    })?;
    Ok(file)
}

fn read_connection(path: &Path) -> anyhow::Result<RememberedController> {
    let file = std::fs::File::open(path).with_context(|| {
        format!(
            "Cannot open saved controller connection {}; use --pair to enroll",
            path.display()
        )
    })?;
    ensure!(
        file.metadata()?.permissions().mode().trailing_zeros() >= 6,
        "Saved controller connection must be private"
    );
    serde_json::from_reader(file).context("Invalid saved controller connection")
}

fn pair_controller(address: String, path: &Path) -> anyhow::Result<()> {
    let endpoint = https_endpoint(&address)?;
    let mut temporary = tempfile::NamedTempFile::new_in(connection_directory(path))?;
    eprint!("Controller pairing code: ");
    io::stderr().flush()?;
    let mut code = String::new();
    io::stdin().read_line(&mut code)?;
    let code = Uuid::parse_str(code.trim()).context("Invalid controller pairing code")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let credential = runtime
        .block_on(redeem_controller_pairing_code(endpoint, code))
        .context("Cannot pair controller")?;
    serde_json::to_writer(
        temporary.as_file_mut(),
        &RememberedController {
            endpoint: address,
            credential,
        },
    )?;
    temporary.as_file().sync_all()?;
    temporary
        .persist(path)
        .with_context(|| format!("Cannot save controller connection {}", path.display()))?;
    eprintln!("Controller connection saved");
    Ok(())
}
